# Проверка реализации dt-нормировки `KalmanFilter` / `ShortSigma`

## Что проверено

- `src/kernel/filter/kalman_filter.rs`
- `src/kernel/filter/sigma_short.rs`
- `src/domain/imbalance/order_feature_filter.rs`
- `src/domain/imbalance/context/imb_context.rs`
- `src/tests/order_domain/order_features_filter_test/order_features_filter_test.rs`
- `design/demo-mode-v2.0.md`, `design/demo-mode-v1.0-замечания.md`

Сборка: `cargo test --no-run` — успешно.
Запуск тестов:
- `order_features_filter_dt_invariance_test` — **проходит**;
- `order_features_filter_history_hold_test` — **падает** на `order_features_filter_test.rs:359` («публикация не появилась после выдержки»).

Что сделано верно:
- `pred_p = old_p + q_time * dt` — соответствует ТЗ `q_step = q_time × dt`;
- окно `ShortSigma` пересчитывается через `dt` (`n_eff = window_sec / dt`);
- `dt` берётся по меткам времени, а не по номиналу;
- дельта-запись в `Retain` отделена от публикации в history;
- добавлены проверки `q_time` и `history_hold_s` в конструкторе.

---

## 1. Критические ошибки (блокеры)

### 1.1. Выдержка history не срабатывает никогда при `history_hold_s > 0`

`kalman_filter.rs:250–257`:

```rust
if relative_change >= self.saving_threshold {
    // Триггер активен. Фиксируем момент взлёта, если выдержка ещё не начата.
    self.since_when_above.store(now_ts);
    let since = self.since_when_above.load();
    let since = if since > 0.0 { since } else { now_ts };
    if self.history_hold_s == 0.0 || now_ts - since >= self.history_hold_s {
```

`since_when_above.store(now_ts)` выполняется **безусловно на каждом вызове** с активным триггером. Сразу после этого `load()` возвращает только что записанное `now_ts`, поэтому `now_ts - since == 0`, и при `history_hold_s > 0` условие публикации всегда ложно. Публикаций в history не будет вообще.

Это подтверждено падением `order_features_filter_history_hold_test`: тест `count_short == 0` проходит ложно (публикаций нет по определению), а `count_long >= 1` падает.

### 1.2. Выдержка не может накопиться даже после исправления строки 252

Даже если записывать `now_ts` только при первом срабатывании, остаётся вторая проблема. `last_saved_x_hat` обновляется при **каждом** срабатывании порога (`kalman_filter.rs:240–241`), поэтому на следующем вызове `relative_change` считается уже относительно нового значения и почти всегда оказывается ниже порога. Следующая ветка (`kalman_filter.rs:247`) сбрасывает `since_when_above` в 0.

Нужны две независимые опорные величины:
- `last_saved_x_hat` — для дельта-записи на диск (обновляется сразу, без выдержки — как требует ТЗ);
- `history_baseline` — последнее **опубликованное** в history значение; относительно него проверяется, держится ли тренд выше порога всё время выдержки.

Эскиз исправления:

```rust
// поле
history_baseline: AtomicF64, // последнее опубликованное значение

// в new
history_baseline: AtomicF64::new(retained.x_hat),

// в eval после дельта-записи в retain:
let baseline = self.history_baseline.load();
if !baseline.is_finite() {
    self.history_baseline.store(new_x_hat);
    return None;
}
let hold_abs = new_x_hat.abs().max(baseline.abs());
let hold_change = if hold_abs == 0.0 { 0.0 } else { (new_x_hat - baseline).abs() / hold_abs };
let since = self.since_when_above.load();
if hold_change >= self.saving_threshold {
    if since <= 0.0 {
        self.since_when_above.store(now_ts);
    }
    if self.history_hold_s == 0.0 || now_ts - self.since_when_above.load() >= self.history_hold_s {
        self.since_when_above.store(0.0);
        self.history_baseline.store(new_x_hat);
        Some(Rms(new_x_hat))
    } else {
        None
    }
} else {
    self.since_when_above.store(0.0);
    None
}
```

### 1.3. `KalmanFilter::eval` вызывается на каждом кадре АЦП, а не на закрытии FFT-окна

Цепочка в `vibro_sensor.rs`: `SqlExport → ImbalanceDetector → OrderFeatureFilter → OrderSpectrum → ...`. `OrderSpectrum::eval` обновляет `ctx.fft_window` только когда `pop_window()` вернул окно (раз в 128 оборотов: 1.28 с на 6000 RPM, 12.8 с на 600 RPM). Но `OrderFeatureFilter::eval` вызывает `filter.eval(&ctx.fft_window, now_ts)` на **каждом** кадре (512 сэмплов / 320 кГц = 1.6 мс).

Следствия:
- `dt` в фильтре ≈ 1.6 мс вместо 1.28…12.8 с;
- одно и то же измерение обрабатывается 800…2900 раз подряд;
- `p` уменьшается на каждой такой коррекции как при множестве независимых измерений;
- триггер `relative_change` срабатывает на первом кадре, а на следующем (с тем же `fft_window`) сбрасывается в 0 — выдержка снова не накапливается;
- `timestamp_millis` при шаге 1.6 мс даёт квантование до 0.5 мс (до ~30% ошибки `dt`).

Минимальное исправление — явный признак обновления спектра в контексте:
- в `ImbContext` добавить `pub fft_updated: bool`;
- в `OrderSpectrum::eval` после `self.fft.process(&mut ctx.fft_window)` выставлять `ctx.fft_updated = true`;
- в `OrderFeatureFilter::eval` после `child.eval` и проверки ошибки: если `!ctx.fft_updated` — вернуть `ctx` без обработки; иначе сбросить флаг и обработать фильтры;
- в тестах выставлять `fft_updated = true` при подмене `fft_window`.

Тесты `order_features_filter_*` сейчас подают новое окно на каждом шаге, поэтому не воспроизводят реальный конвейер и не ловят эту проблему.

### 1.4. `ShortSigma::eval` при `dt > window_sec` даёт `beta > 1`

`sigma_short.rs:57–59`:

```rust
let n_eff = self.window_sec / dt.max(1e-3);
let beta = 2.0 / (n_eff + 1.0);
```

При паузе больше окна (`dt > window_sec`, например остановка вала, пропуск кадров, долгий перерыв) `n_eff < 1`, и `beta > 1` (до 2.0). Тогда `(1 - beta)` отрицательно: среднее и дисперсия могут стать отрицательными, EMA теряет устойчивость. Клампится только результат `sqrt(max(0))`, но `mu` сохраняется испорченным.

Исправление — ограничить коэффициент:

```rust
let n_eff = self.window_sec / dt.max(1e-3);
let beta = (2.0 / (n_eff + 1.0)).min(1.0);
```

Альтернатива, математически более корректная для непрерывного времени: `beta = 1.0 - (-dt / (0.5 * window_sec)).exp()` (всегда в `(0, 1)`), но она изменит численную эквивалентность старым тестам.

Дополнительно: в `ShortSigma` нет проверки `old_var.is_finite()`. Один NaN на входе навсегда оставляет `variance = NaN`, после чего `sigma.max(0.0)` возвращает 0.0, то есть оценка шума молча обнуляется. Нужна защита:

```rust
let mut old_var = self.variance.load();
if !old_var.is_finite() { old_var = 0.0; }
```

### 1.5. `q_time == 0` и первый вызов с `retained = NaN` дают `0/0 = NaN`

Конструктор разрешает `q_time >= 0.0` (`kalman_filter.rs:141`). При `q_time == 0.0`, `retained.x_hat = NAN` (значение по умолчанию) и `retained.p = NAN`:

- `ShortSigma::eval` на первом вызове даёт `sigma = 0`;
- `old_p = sigma² = 0`;
- `pred_p = 0 + 0 = 0`;
- `gain = 0 / (0 + 0) = NaN`.

`x_hat` и `p` становятся `NaN`, и в этом состоянии выполняется `retain.store(Retained::new(NaN, NaN))` — NaN уходит на диск. Нужно либо требовать `q_time > 0.0`, либо защитить знаменатель:

```rust
let denom = pred_p + sigma_eff.powi(2);
let gain = if denom > 0.0 { pred_p / denom } else { 0.0 };
```

---

## 2. Несоответствие ТЗ `demo-mode-v2.0.md`

| Пункт ТЗ | Реализация | Комментарий |
|---|---|---|
| `q_step = q_time × dt` | `pred_p = old_p + q_time * dt` | ✅ соответствует |
| `окно_σ = окно_секунд / dt` | `n_eff = window_sec / dt.max(1e-3)` | ⚠️ соответствует, но `beta > 1` при `dt > window_sec` (см. 1.4) |
| `dt` по меткам времени, не номинал | `frame.ts` в `OrderFeatureFilter` | ⚠️ метка кадра, но вызов на каждом кадре (см. 1.3) |
| `σ_eff = max(ShortSigma, σ_min)`, `σ_min = 0.5% от RMS` | **отсутствует** | В `eval` используется `sigma.powi(2)` напрямую |
| Порог history 2.0% (4σ) | `saving_threshold = 0.01` (1%) | Не соответствует ТЗ |
| Параметры `q_time`, `σ_min`, окно, порог — в конфиг | Захардкожены в `imb_context.rs` | `q_time = 1e-7 / 4.65`, `window = 46.5 с`, `hold = 3 суток`, `threshold = 0.01` |
| Синтетические тесты: ступенька 3 дня, рампа 1.5% за 7 дней, ступенька 1 день, независимость от оборотов | Есть только `dt_invariance` и падающий `history_hold` | Обязательные сценарии ТЗ не покрыты |

Дополнительно:
- `history_hold_s = 3 суток` и условие `>=`: ступенька длительностью ровно 3 суток попадёт в history, тогда как ТЗ требует «ступенька 3 дня — не должна попасть». Нужно либо `hold > 3 суток`, либо строгое `>` с запасом на шаг.
- `DEFAULT_DT_SEC = 1.28` захардкожен под 6000 RPM и текущие `N_fft`/`N_rev`. При других настройках (в тестах — 1650 RPM, `t_step = 4.65 с`) первый `dt` неверен. Лучше передавать номинальный шаг в конструктор из конфига.
- `since_when_above` не сохраняется в `Retained`: после рестарта выдержка начинается заново. Для 3 суток это может быть существенно — нужно решение по ТЗ.

---

## 3. Производительность (отдельно)

1. **Главная дыра — п. 1.3**: `OrderZone::integrate` и вся логика фильтра выполняются для 6 зон на каждом кадре, хотя `fft_window` обновляется раз в 800…2900 кадров. Исправление флагом `fft_updated` убирает практически всю лишнюю работу (порядок — сотни-тысячи вызовов `integrate` на одно окно на датчик).
2. **Тесты**: `fft_window.clone()` на каждом шаге цикла копирует ~128 КБ (`num_bins = 16384`). В `stationary_test` это ~557 000 шагов → десятки гигабайт копирования, отсюда 24 с на `history_hold_test`. Буфер можно переиспользовать (заполнять in-place), не клонируя.
3. `Retained::new` вызывает `chrono::Utc::now()` при каждом сохранении — на горячем пути редко, но лучше передавать `now_ts` для согласованности с метками кадров.
4. Атомики с `Ordering::Relaxed` не дают атомарности всей последовательности `(x_hat, p, last_ts, since_when_above)`. Сейчас конвейер однопоточный, но `&self` подразумевает потокобезопасность; при конкурентном вызове возможна гонка. Стоит либо задокументировать «только один поток», либо использовать внутреннюю синхронизацию.

---

## 4. Качество документации

Для `KalmanFilter` (сложная математика) не хватает полного инженерного описания. Стоит добавить в doc-comment класса и `eval`:

- **Модель**: `x_k = x_{k-1} + w_k`, `w_k ~ N(0, q_time·dt_k)`; `z_k = x_k + v_k`, `v_k ~ N(0, σ_eff²)`.
- **Единицы**: `x_hat` [RMS], `p` [RMS²], `q_time` [RMS²/с], `dt` [с], `σ` [RMS], `now_ts` [unix-с], `history_hold_s` [с], `saving_threshold` [безразмерный].
- **Этапы**: прогноз `p⁻ = p + q_time·dt`, `x⁻ = x_hat`; `K = p⁻ / (p⁻ + σ_eff²)`; обновление `x_hat = x⁻ + K·(z − x⁻)`, `p = (1 − K)·p⁻`.
- **Начальные условия**: `x_hat = NaN` → первая RMS; `p = NaN` → `σ²`; на первом вызове `σ = 0` → `p = 0`; `retained.x_hat` конечное → `last_saved_x_hat` берётся оттуда.
- **Контракт `eval`**: `Some(Rms)` — подтверждённый тренд для history; `None` — публикации нет; запись в `Retain` от выдержки не зависит.
- **Условие триггера**: `relative_change = |x − last_saved| / max(|x|, |last_saved|)`; отметить, что это не «от последнего сохранённого», как сейчас написано в поле `saving_threshold`, а от максимума модулей.
- **Поведение при `dt ≤ 0`, `now_ts = 0`, скачке часов назад, рестарте** (`last_ts` и `since_when_above` не сохраняются).

Исправить неточности:
- `eval` возвращает `Option<Rms<f64>>`, а не `Some(f64)`;
- `q_time`: «Рекомендуемый диапазон: от 1e-6 до 1e-8 **за шаг номинальной длительности**» — противоречит новой семантике; должно быть «за 1 секунду» (или «[RMS²/с]»);
- `ShortSigma`: «ВременнАя константа забывания (эффективная длина окна)» — пояснить, что при `β = 2/(n_eff+1)` эффективная постоянная времени составляет примерно `window_sec/2`, а не `window_sec`;
- `ShortSigma::eval`: явно указать, что возвращается СКО, а не дисперсия, и описать ограничение `β ≤ 1`.

---

## 5. Тесты

### Что есть
- Интеграционные тесты через `OrderFeatureFilter`:
  - `order_features_filter_stationary_test` — 30 дней, `history_hold_s = 0.0`, регрессия старого поведения;
  - `order_features_filter_dt_invariance_test` — проходит;
  - `order_features_filter_history_hold_test` — **падает** (блокер 1.1).
- Отдельных юнит-тестов `KalmanFilter` и `ShortSigma` нет вообще (в файлах отсутствуют `#[cfg(test)] mod tests`).

### Чего не хватает (минимальный набор)
Нужны тесты, фиксирующие математику и размерности:

```rust
// src/kernel/filter/kalman_filter.rs (mod tests)

/// p_pred = p + q_time * dt: шаг с dt=2 с даёт вдвое больший прирост p, чем dt=1 с.
#[test]
fn dt_scales_process_noise() { todo!() }

/// Выдержка history: ступенька +5% при hold = 3 суток.
/// До истечения срока — None, после — ровно один Some.
#[test]
fn history_hold_requires_real_time() { todo!() }

/// Ступенька 3 дня не должна попасть в history (ТЗ v2.0, разд. 7).
#[test]
fn step_3_days_not_in_history() { todo!() }

/// Ступенька 1 день не должна попасть в history.
#[test]
fn step_1_day_not_in_history() { todo!() }

/// Рампа 1.5% за 7 дней должна попасть в history.
#[test]
fn ramp_1_5_percent_7_days_in_history() { todo!() }

/// 600 и 6000 RPM дают одинаковый отклик в секундах.
#[test]
fn independent_of_rpm() { todo!() }

/// q_time == 0, retained = NaN: x_hat, p и retain остаются конечными.
#[test]
fn zero_q_time_first_call_no_nan() { todo!() }

/// Скачок часов назад: dt >= 1e-3, состояние остаётся конечным.
#[test]
fn clock_rollback_is_clamped() { todo!() }

/// Retain: store вызывается только при |Δ| >= saving_threshold.
#[test]
fn retain_store_only_on_threshold() { todo!() }

// src/kernel/filter/sigma_short.rs (mod tests)

/// Одинаковое окно в секундах при разном dt даёт одинаковую дисперсию на одном горизонте.
#[test]
fn short_sigma_dt_scaling() { todo!() }

/// dt > window_sec: beta <= 1, дисперсия >= 0, mu не выходит за диапазон входов.
#[test]
fn short_sigma_large_dt_stable() { todo!() }

/// NaN на входе не отравляет variance навсегда.
#[test]
fn short_sigma_nan_recovery() { todo!() }
```

Также стоит ужесточить `history_hold_test`: после исправления проверять `count_long == 1`, а не `>= 1`, и добавить прогон с реальной схемой вызовов (много кадров с одним `fft_window`).

---

## 6. Косметика (в самом конце)

- Опечатки: «Во периоды» → «В периоды», «Этот свойство» → «Это свойство», «изменнеия» → «изменения», «макировки» → «маркировки», «имя зоны имя зоны» → «имя зоны».
- `Some(f64)` в doc-comment `eval` → `Option<Rms<f64>>`.
- Локальную переменную `sigma` в `ShortSigma::eval` (она хранит дисперсию) лучше переименовать в `new_var`, чтобы не путать с СКО.