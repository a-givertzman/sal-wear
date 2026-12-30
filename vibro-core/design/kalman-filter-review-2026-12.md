## 3. NaN на входе может проскочить в публикацию

Если `x = value.integrate(orders).value()` пришёл `NaN` (например, NaN в `fft_window`; `OrderZone::integrate` его не отфильтровывает), то:

- `sigma_eff = sigma.max(sigma_min_rel * x.abs())` — `f64::max` вернёт `sigma`, это ок;
- `new_x_hat = NaN`;
- `relative_change = NaN`, `NaN >= threshold` = false — retain не пишется, это ок;
- `hold_change = NaN`, `NaN < threshold` = false — **выдержка не сбрасывается**;
- если `since` уже истёк (или `history_hold_s == 0`), выполняется `Some(Rms(NaN))` и `history_baseline = NaN`.

На следующем вызове `!baseline.is_finite()` восстановит baseline, но одна NaN-публикация уже ушла. Простая защита в начале `eval` после получения `new_x_hat`:

```rust
if !new_x_hat.is_finite() {
    return None;
}
```

(и не трогать `history_baseline`/`since_when_above` в этом вызове).

---

## 4. `0.0` как маркер «не было вызовов» / «выдержка не активна»

`last_ts` и `since_when_above` инициализируются `0.0` (`kalman_filter.rs:225–226`), и проверки используют `<= 0.0` (`:242`, `:345`). Но `0.0` — валидная метка времени (unix epoch, относительное время в тестах). Два следствия:

1. Если первый вызов `eval` пришёл с `now_ts = 0.0`, то `last_ts` остаётся `0.0`, и **второй** вызов снова получит `default_dt_sec` вместо `now_ts - 0`.
2. Если первое срабатывание триггера произошло при `now_ts = 0.0`, `since_when_above.store(0.0)` неотличим от «не активно», и на следующем шаге момент взлёта перезаписывается.

Сейчас в юнит-тестах это скрыто тем, что `default_dt_sec` совпадает с шагом `run`, а в интеграционных тестах `t0 = Utc::now() > 0`. Документация «`now_ts = 0` на первом вызове — допустим» неточна: второй `dt` тоже будет номинальным.

Рекомендация — использовать `NaN` как «не инициализировано»:

```rust
last_ts: AtomicF64::new(f64::NAN),
since_when_above: AtomicF64::new(f64::NAN),

fn dt(&self, now_ts: f64) -> f64 {
    let last = self.last_ts.load();
    self.last_ts.store(now_ts);
    if last.is_finite() { (now_ts - last).max(1e-3) } else { self.default_dt_sec }
}
// и в eval:
if !self.since_when_above.load().is_finite() {
    self.since_when_above.store(now_ts);
}
// сброс выдержки:
self.since_when_above.store(f64::NAN);
```

---

## 5. `history_baseline` не сохраняется в `Retained`

После рестарта `history_baseline = retained.x_hat`, то есть последнее значение дельта-записи (`last_saved_x_hat`), а не последняя публикация, и `since_when_above` сбрасывается. Это задокументировано в `kalman_filter.rs:91–92`, но для выдержки 3 суток рестарт датчика/процесса отодвигает публикацию ещё на 3 суток. Нужно решение по ТЗ: либо сохранять `history_baseline` и `since_when_above` в `Retained` (добавив поля с `#[serde(default)]` для совместимости), либо явно зафиксировать, что рестарт сбрасывает выдержку.

---

## 6. `independent_of_rpm`: допуск 4 ч

Тест проходит, но фиксирует, что моменты публикаций на 6000 и 600 RPM разъезжаются до 4 ч (фактически ~2.4 ч). Это свойство дискретной модели `p⁻ = p + q_time·dt`: постоянная времени зависит от шага как `sqrt(dt)`. ТЗ говорит «600 и 6000 RPM дают одинаковый отклик в секундах»; сейчас это приближённо. Если ТЗ требует строгой независимости — нужно переходить к непрерывной модели ковариации (или пересчитывать `q_time·dt` с поправкой на шаг). Если приближённости достаточно — стоит явно записать допуск в ТЗ/документацию, а не только в комментарий теста.
