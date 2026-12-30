use std::sync::Arc;

use crate::{Order, Retain, Rms, num_complex::Complex};
use sal_core::dbg::Dbg;
use serde::{Deserialize, Serialize};
use crate::{AtomicF64, OrderZone, ShortSigma, me};

/// Структура, для долгосрочного сохранения состояния на диск.
/// Содержит все переменные, необходимые для бесшовного восстановления фильтра Калмана
/// после перезапуска системы без потери накопленной истории износа.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Retained {
    /// Чистая (отфильтрованная) оценка энергии диагностической зоны на текущий момент.
    pub x_hat: f64,
    /// Внутренняя ошибка/неопределенность фильтра (ковариация ошибки оценки).
    pub p: f64,
    /// Unix-timestamp момента последнего сохранения (для ведения долгосрочных трендов).
    pub ts: u64,
    /// Последнее опубликованное в history значение — опора триггера выдержки.
    /// Отдельно от x_hat: дельта-запись на диск и публикация разведены.
    /// NaN — публикаций ещё не было (значение по умолчанию для старых файлов).
    #[serde(default = "Retained::nan")]
    pub history_baseline: f64,
    /// Момент взлёта тренда над порогом (unix-секунды, дробные), начало выдержки.
    /// NaN — выдержка не активна. Сохранение не даёт рестарту отодвинуть
    /// почти подтверждённый тренд ещё на history_hold_s секунд.
    #[serde(default = "Retained::nan")]
    pub since_when_above: f64,
}
impl Retained {
    fn nan() -> f64 { f64::NAN }
}
impl Default for Retained {
    /// Создает `Retained` с текущей меткой времени
    fn default() -> Self {
        let ts = chrono::Utc::now().timestamp().max(0) as u64;
        Self { x_hat: f64::NAN, p: f64::NAN, ts, history_baseline: f64::NAN, since_when_above: f64::NAN }
    }
}

/// ### Адаптивный фильтр Калмана долгосрочной памяти
///
/// #### Назначение
/// Отслеживает истинное техническое состояние оборудования (дефекты, развивающиеся днями,
/// неделями и месяцами), полностью игнорируя кратковременные динамические всплески при
/// пусках, остановах и технологических флуктуациях нагрузки.
///
/// #### Модель и единицы
/// Состояние (медленный дрейф износа): `x_k = x_{k-1} + w_k`, `w_k ~ N(0, q_time·dt_k)`;
/// измерение: `z_k = x_k + v_k`, `v_k ~ N(0, σ_eff²)`.
///
/// |                     Величина                       |        Единицы       |
/// |----------------------------------------------------|----------------------|
/// | `x_hat`                                            |     RMS              |
/// | `p`                                                |    RMS²              |
/// | `q_time`                                           |  RMS²/с              |
/// | `dt`, `now_ts`, `history_hold_s`, `default_dt_sec` | с (unix-с для меток) |
/// | `σ`, `σ_min`                                       | RMS                  |
/// | `saving_threshold`, `sigma_min_rel`                | безразмерные (доли)  |
///
/// Этапы на каждом вызове `eval`: прогноз `p⁻ = p + q_time·dt`, `x⁻ = x_hat`;
/// коэффициент `K = p⁻ / (p⁻ + σ_eff²)`; обновление `x_hat = x⁻ + K·(z − x⁻)`,
/// `p = (1 − K)·p⁻`.
///
/// #### Нормировка по времени
/// Процессный шум задан В ПЕРЕСЧЕТЕ НА 1 СЕКУНДУ (q_time), а не «на измерение». FFT-окна
/// закрываются по оборотам вала, поэтому шаг измерений плавает от 1.28 с (6000 RPM)
/// до 12.8 с (600 RPM). Привязка q к числу вызовов делала поведение фильтра зависящим
/// от оборотов: p += q_time·dt растёт одинаково за реальное время при любых оборотах.
///
/// #### Пол измерения
/// `σ_eff = max(ShortSigma, σ_min)`, где `σ_min = sigma_min_rel · |z|`. Пол гарантирует,
/// что даже на идеально гладком сигнале фильтр не получает нулевую сигму (иначе
/// `p → 0`, `gain → 1` и любой одиночный выброс проходил бы в тренд без сглаживания).
///
/// #### Инженерный принцип адаптации
/// Фильтр Калмана непрерывно балансирует между двумя силами: неопределенностью своей
/// математической модели старения (параметр Q) и неопределенностью текущего измерения
/// (динамическая сигма из Контура 1).
///
/// #### Начальные условия
/// `retained.x_hat = NaN` → первым состоянием станет первая RMS;
/// `retained.p = NaN` → начальным `p` станет `σ_eff²` первого измерения.
/// При рестарте с конечным `retained` фильтр продолжает от сохранённого состояния.
///
/// #### Публикация в history
/// Публикация в history/на графики — двухступенчатая: (1) тренд сдвинулся относительно
/// последней ПУБЛИКАЦИИ на `saving_threshold` и больше (триггер), (2) с триггера прошло
/// больше `history_hold_s` СЕКУНД реального времени (выдержка, строго `>`), по меткам
/// `now_ts`. Без выдержки на быстром валу случайный всплеск давал бы в 10 раз больше
/// публикаций, чем на медленном. Триггер считается от `history_baseline` (последняя
/// публикация), а не от последней дельта-записи на диск: дельта-запись идёт сразу
/// при пересечении порога и без отдельной опоры выдержка сгорала бы на каждом шаге.
/// Дельта-запись на диск выдержки НЕ требует: стейт Калмана пишется на каждое
/// значимое изменение, чтобы не потеряться при рестарте. `history_baseline` и
/// `since_when_above` сохраняются в `Retained` вместе со стейтом: рестарт продолжает
/// начатую выдержку, а не отодвигает почти подтверждённый тренд ещё на history_hold_s.
/// Устойчивость тренда проверяется как `|x − baseline| / max(|x|, |baseline|)`.
///
/// #### Контракт `eval`
/// Возвращает `Some(Rms)` — подтверждённый выдержкой тренд для history; `None` —
/// публикации нет (тренд стабилен, выдержка не выдержалась или это первый вызов).
/// Запись в `Retain` от результата не зависит и выполняется по своему порогу.
///
/// #### Поведение при аномалиях времени
/// `dt ≤ 0` (сбой потока, скачок часов назад) клампится до 1 мс. `now_ts = 0` —
/// валидная метка времени (маркер первого вызова — NaN, не 0.0), первый `dt`
/// считается по `default_dt_sec`. При
/// `q_time = 0` и нулевой `σ_eff` знаменатель коэффициента Калмана вырождается
/// в ноль — `gain` принудительно 0, состояние остаётся конечным.
///
/// * **При пуске/резонансе**: Контур 1 выдает гигантскую краткосрочную дисперсию. Фильтр
///   видит, что датчик «в панике», вычисляет коэффициент Калмана K_t ≈ 0, полностью закрывает
///   «ворота» для новых данных и выдает значение, основанное исключительно на своей истории.
/// * **При плавном износе**: Сигнал растет медленно, Контур 1 фиксирует низкую дисперсию
///   (сигнал чистый). Фильтр открывает коэффициент K_t и плавно подтягивает долгосрочный
///   тренд вслед за реальной деградацией подшипника/муфты.
pub struct KalmanFilter {
    /// Идентификатор зоны диагностики (например, "order 1x_rpm", "0.5x_rpm").
    order_id: String,
    /// Скорость естественного старения оборудования (дисперсия процесса Q)
    /// В ПЕРЕСЧЕТЕ НА 1 СЕКУНДУ: pred_p = old_p + q_time·dt, где dt — реальное время
    /// с прошлого вызова по меткам времени. [RMS²/с]
    /// Поскольку дефекты растут неделями, этот параметр должен быть микроскопическим.
    /// Рекомендуемый диапазон: 1e-6…1e-8 RMS²/с (подбирается под скорость износа).
    q_time: f64,
    /// Порог чувствительности для дельта-сохранения на диск и публикации в history
    /// (в долях/процентах). Значение 0.02 означает, что тренд считается изменившимся,
    /// если он сдвинулся более чем на 2% от опорного значения. Защищает Flash-память
    /// от преждевременного износа, а history — от публикаций на шуме.
    saving_threshold: f64,
    /// Выдержка публикации в history, СЕКУНДЫ реального времени.
    /// Тренд считается подтверждённым (публикуется в history) только если он держится
    /// выше saving_threshold непрерывно больше history_hold_s секунд (по меткам now_ts,
    /// строгое сравнение). 0.0 — выдержка отключена (публикация сразу при триггере).
    history_hold_s: f64,
    /// Минимальное СКО измерения в долях от текущей RMS: σ_min = sigma_min_rel · |z|.
    /// Пол измерения σ_eff = max(ShortSigma, σ_min). ТЗ demo-mode-v2.0: 0.005 (0.5%).
    sigma_min_rel: f64,
    /// Номинальный шаг фильтрации (секунды), применяемый при самом первом вызове `eval`
    /// после старта/перезапуска, когда предыдущая метка времени еще не известна.
    /// Не влияет на установившийся режим: дальше dt всегда считается по меткам времени.
    /// Передаётся из конфигурации под реальный механизм (шаг FFT-окна при номинальных оборотах).
    default_dt_sec: f64,
    // Переменные состояния фильтра (Стейт)
    x_hat: AtomicF64,
    /// Внутренняя ошибка/неопределенность фильтра (ковариация ошибки оценки). [RMS²]
    p: AtomicF64,
    // Внутренний трекер для контроля дельта-записи (опора — последнее значение, ушедшее на диск)
    last_saved_x_hat: AtomicF64,
    /// Последнее ОПУБЛИКОВАННОЕ в history значение. Опора триггера выдержки: только
    /// относительно него проверяется, держится ли тренд выше порога всё время выдержки.
    /// Не совпадает с `last_saved_x_hat` (дельта-запись на диск идёт без выдержки).
    history_baseline: AtomicF64,
    /// Метка времени последнего вызова eval (unix-секунды, дробные).
    /// NaN — вызовов ещё не было (0.0 — валидная метка, маркером не является).
    last_ts: AtomicF64,
    /// Метка времени (unix-секунды) момента, когда тренд впервые превысил saving_threshold
    /// относительно history_baseline. NaN — сейчас тренд ниже порога (или выдержка
    /// ещё не начиналась). По истечении history_hold_s секунд от этой метки тренд
    /// публикуется. Сохраняется в Retained: рестарт продолжает начатую выдержку,
    /// а не начинает её заново.
    since_when_above: AtomicF64,
    // Канал отправки обновлений в поток долгосрочной записи
    retain: Arc<Retain>,
    // Входное значение (чистое или интегрированное по некоторой ширине полосы)
    value: OrderZone,
    /// Текущая краткосрочная дисперсия
    sigma: ShortSigma,
    dbg: Dbg,
}
//
impl KalmanFilter {
    /// Создает экземпляр фильтра Калмана.
    /// - `parent` - Идентификатор родительской сущности (для отладки).
    /// - `id` — имя зоны порядка (например, 1.0x, 3.0x, BFSI...), в том числе для маркировки в retain файле.
    /// - `q_time` — скорость старения процесса за 1 секунду (пересчет из прежнего q: q_time = q / t_step_номинал). [RMS²/с]
    /// - `saving_threshold` — порог изменения тренда для дельта-записи на диск и публикации в history (например, 0.02 для 2%).
    /// - `history_hold_s` — выдержка подтверждения тренда перед публикацией в history, СЕКУНДЫ
    ///   реального времени. 0.0 — публиковать сразу при триггере. На проде — порядка суток.
    /// - `sigma_min_rel` — минимальное СКО измерения в долях от RMS (пол измерения: σ_eff = max(ShortSigma, sigma_min_rel·|z|)).
    /// - `default_dt_sec` — номинальный шаг фильтрации (секунды) для первого вызова после старта/перезапуска.
    /// - `retained` — ранее сохраненное состояние с диска (при первом запуске передать начальные базовые значения).
    /// - `retain` — канал отправки данных на диск.
    /// - `value` — Входное значение (чистое или интегрированное по некоторой ширине полосы)
    /// - `sigma` — Текущая краткосрочная дисперсия
    pub fn new(
        parent: impl AsRef<str>,
        id: impl AsRef<str>,
        q_time: f64,
        saving_threshold: f64,
        history_hold_s: f64,
        sigma_min_rel: f64,
        default_dt_sec: f64,
        retained: Retained,
        retain: Arc<Retain>,
        value: OrderZone,
        sigma: ShortSigma,
    ) -> Self {
        let id = id.as_ref();
        let dbg = Dbg::new(parent, format!("{}({})", me::<Self>(), id));
        assert!(
            q_time.is_finite() && q_time >= 0.0,
            "q_time {q_time} должна быть конечной и >= 0.0 (старение за 1 секунду)"
        );
        assert!(
            saving_threshold.is_finite() && saving_threshold > 0.0,
            "saving_threshold {saving_threshold} должна быть конечной и > 0.0"
        );
        assert!(
            history_hold_s.is_finite() && history_hold_s >= 0.0,
            "history_hold_s {history_hold_s} должна быть конечной и >= 0.0 (выдержка в секундах)"
        );
        assert!(
            sigma_min_rel.is_finite() && sigma_min_rel >= 0.0,
            "sigma_min_rel {sigma_min_rel} должна быть конечной и >= 0.0 (доля от RMS)"
        );
        assert!(
            default_dt_sec.is_finite() && default_dt_sec > 0.0,
            "default_dt_sec {default_dt_sec} должна быть конечной и > 0.0 (секунды)"
        );
        Self {
            order_id: id.to_string(),
            q_time,
            saving_threshold,
            history_hold_s,
            sigma_min_rel,
            default_dt_sec,
            x_hat: AtomicF64::new(retained.x_hat),
            p: AtomicF64::new(retained.p),  // на старте должно быть NAN, тогда начальным значением будет первая RMS
            last_saved_x_hat: AtomicF64::new(retained.x_hat),
            history_baseline: AtomicF64::new(
                // Старые файлы без поля: опора — последнее сохранённое значение
                // (прежнее поведение при рестарте).
                if retained.history_baseline.is_finite() { retained.history_baseline } else { retained.x_hat }
            ),
            last_ts: AtomicF64::new(f64::NAN),
            since_when_above: AtomicF64::new(retained.since_when_above),
            retain,
            value,
            sigma,
            dbg,
        }
    }
    /// Реальное время в секундах с прошлого вызова (по меткам времени, не по номиналу).
    /// При плавающих оборотах номинал врать не может — окна FFT закрываются по оборотам.
    /// Первый вызов после старта считается по номинальному шагу: стоянка системы между
    /// перезапусками не должна раздувать неопределенность p. Маркер «не было вызовов»
    /// — NaN, потому что 0.0 — валидная метка времени.
    /// dt.max(1e-3) — защита от нулевого/отрицательного шага (сбой потока, скачок часов назад).
    #[inline]
    fn dt(&self, now_ts: f64) -> f64 {
        let last = self.last_ts.load();
        self.last_ts.store(now_ts);
        if last.is_finite() { (now_ts - last).max(1e-3) } else { self.default_dt_sec }
    }
    /// Отправляет состояние фильтра в Retain. history_baseline и since_when_above
    /// снимаются с атомиков ПОСЛЕ их обновления: дельта-запись не должна затирать
    /// начатую выдержку, иначе рестарт отодвинул бы почти подтверждённый тренд
    /// ещё на history_hold_s секунд.
    fn retain_state(&self, x_hat: f64, p: f64, now_ts: f64) {
        let state = Retained {
            x_hat, p,
            ts: now_ts.max(0.0) as u64,
            history_baseline: self.history_baseline.load(),
            since_when_above: self.since_when_above.load(),
        };
        let _ = self.retain.store(&self.order_id, state);
    }
    /// Возвращает индекс целевого порядка (например, 1.0x => 128, 3.0x => 256, BFSI => 1204...)
    pub fn order_index(&self) -> usize {
        self.value.target_index()
    }
    /// Возвращает целевого порядка (например, 1.0x => 1.0, 3.0x => 3.0...)
    pub fn target_order(&self) -> Order {
        self.value.target_order()
    }
    /// Возвращает имя целевого порядка (например, 1.0x, 3.0x, BFSI...)
    pub fn order_id(&self) -> &str {
        &self.order_id
    }
    /// Основной шаг фильтрации.
    /// - `orders` - массив результатов FFT
    /// - `now_ts` - метка времени текущего измерения (unix-секунды, дробные),
    ///   по ней считается реальный dt между измерениями.
    ///
    /// Возвращает `Some(Rms)` с подтверждённым выдержкой новым значением тренда
    /// для history/графиков. Возвращает `None`, если публикации нет (тренд стабилен,
    /// выдержка не выдержалась или это первый вызов). Дельта-запись на диск
    /// от результата не зависит.
    #[inline]
    pub fn eval(&self, orders: &[Complex<f32>], now_ts: f64) -> Option<Rms<f64>> {
        let x = self.value.integrate(orders).value();
        // NaN/±Inf на входе (битый спектр): не обновляем состояние и не публикуем.
        // Без этой проверки hold_change = NaN проходил бы по ветке «триггер активен»
        // и при history_hold_s = 0 в history уходил Some(Rms(NaN)).
        if !x.is_finite() {
            return None;
        }
        // Реальное время с прошлого вызова по меткам времени
        let dt = self.dt(now_ts);
        // Текущая краткосрочная дисперсия (окно в секундах, beta пересчитывается из dt)
        let sigma = self.sigma.eval(x, dt);
        // Пол измерения по ТЗ: σ_eff = max(ShortSigma, σ_min), σ_min = sigma_min_rel·|z|
        let sigma_eff = sigma.max(self.sigma_min_rel * x.abs());
        let old_x_hat = self.x_hat.load();
        let pred_x_hat = if old_x_hat.is_finite() { old_x_hat } else { x };
        let old_p = self.p.load();
        // max(0.0) — защита от отрицательного p из повреждённого retain-файла:
        // иначе pred_p < 0, gain < 0 и фильтр начинает расходиться.
        let old_p = if old_p.is_finite() { old_p.max(0.0) } else { sigma_eff.powi(2) };
        // 1. ЭТАП ПРОГНОЗА (моделирование шага времени)
        // Предполагаем, что износ равен предыдущему, но неопределенность модели (p)
        // возрастает на величину старения за реально прошедшее время: q_time·dt.
        // При большем dt (медленный вал) p стареет за то же реальное время так же,
        // как на быстром: поведение одинаково в секундах на любых оборотах.
        let pred_p = old_p + self.q_time * dt;
        // 2. РАСЧЕТ КОЭФФИЦИЕНТА КАЛМАНА (Динамический вес доверия)
        // В знаменателе складываются неопределенность модели и текущий шум (дисперсия) из Контура 1.
        // При пуске sigma_short_sq стремится к бесконечности => gain стремится к 0.
        // denom > 0.0 — защита от вырождения: q_time = 0 и σ_eff = 0 дают 0/0 = NaN.
        let denom = pred_p + sigma_eff.powi(2);
        let gain = if denom > 0.0 { pred_p / denom } else { 0.0 };
        // 3. ЭТАП ОБНОВЛЕНИЯ (Коррекция прогноза новыми данными с учетом веса)
        let new_x_hat = pred_x_hat + gain * (x - pred_x_hat);
        let new_p = (1.0 - gain) * pred_p;
        // Сохраняем обновленный стейт обратно в атомики для следующих шагов
        self.x_hat.store(new_x_hat);
        self.p.store(new_p);
        // 4. ОПТИМИЗАЦИЯ ЗАПИСИ НА ДИСК (Дельта-фильтрация IO-операций)
        let last_saved = self.last_saved_x_hat.load();
        let last_saved = if !last_saved.is_finite() {
            self.last_saved_x_hat.store(new_x_hat);
            self.retain_state(new_x_hat, new_p, now_ts);
            new_x_hat
        } else {
            last_saved
        };
        // Находим абсолютное значение для масштабирования
        let abs_val = new_x_hat.abs().max(last_saved.abs());
        // Вычисляем модуль относительного изменения тренда
        let relative_change = if abs_val == 0.0 {
            0.0
        } else {
            (new_x_hat - last_saved).abs() / abs_val
        };
        // Если тренд сдвинулся сильнее порога — стейт пишется на диск (без выдержки:
        // стейт не должен потеряться при рестарте). Публикация в history — отдельно, с выдержкой.
        if relative_change >= self.saving_threshold {
            self.last_saved_x_hat.store(new_x_hat);
            // Отправляем в канал без блокировки текущего потока обработки спектра.
            self.retain_state(new_x_hat, new_p, now_ts);
        }
        // 5. ПУБЛИКАЦИЯ В HISTORY (триггер + выдержка в секундах реального времени)
        // Триггер считается от history_baseline (последняя ПУБЛИКАЦИЯ), а не от
        // last_saved_x_hat: дельта-запись на диск идёт сразу при пересечении порога,
        // и при опоре на неё относительное изменение на следующем шаге падало бы
        // под порог, сжигая начатую выдержку на каждом шаге.
        let baseline = self.history_baseline.load();
        if !baseline.is_finite() {
            // Первый вызов после старта: запоминаем отправную точку, публикации нет
            self.history_baseline.store(new_x_hat);
            return None;
        }
        let hold_abs = new_x_hat.abs().max(baseline.abs());
        let hold_change = if hold_abs == 0.0 {
            0.0
        } else {
            (new_x_hat - baseline).abs() / hold_abs
        };
        if hold_change < self.saving_threshold {
            // Тренд вернулся под порог — начатая выдержка сгорает, следующий взлёт
            // начнёт счёт времени заново.
            self.since_when_above.store(f64::NAN);
            return None;
        }
        // Триггер активен. Фиксируем момент взлёта, только если выдержка ещё не начата:
        // безусловная перезапись now_ts на каждом шаге обнуляла бы накопленное время.
        if !self.since_when_above.load().is_finite() {
            self.since_when_above.store(now_ts);
        }
        // history_hold_s == 0.0 — выдержка отключена (публикация сразу при триггере).
        // Строгое >: ступенька длительностью ровно history_hold_s ещё не подтверждена.
        if self.history_hold_s == 0.0 || now_ts - self.since_when_above.load() > self.history_hold_s {
            self.since_when_above.store(f64::NAN); // выдержка истрачена — сброс для следующего взлёта
            self.history_baseline.store(new_x_hat);
            // Публикация — значимое событие: сохраняем состояние целиком,
            // чтобы рестарт продолжил с подтверждённого тренда.
            self.retain_state(new_x_hat, new_p, now_ts);
            log::debug!("{}.eval | Order {}, {new_x_hat}", self.dbg, self.order_id);
            Some(Rms(new_x_hat))
        } else {
            // Тренд выше порога, но выдержка ещё не выдержалась — не публикуем
            None
        }
    }
}
//
//
#[cfg(test)]
mod tests {
    use super::*;
    use sal_core::dbg::Dbg;
    // Параметры производственного фильтра (imb_context) при 1650 RPM:
    // q_time = 1e-7 / t_step_ном, t_step_ном = 4.65 с. Порог и пол — по ТЗ demo-mode-v2.0.
    const Q_TIME: f64 = 1e-7 / 4.65;
    const THRESHOLD: f64 = 0.02;
    const SIGMA_MIN_REL: f64 = 0.005;
    const DT_NOM: f64 = 4.65;
    const N_FFT: usize = 1024;
    const TARGET_INDEX: usize = 16; // 1.0x при samples_per_rev = 64, n_fft = 1024 (ΔO = 0.0625)
    /// Спектр с единственным пиком на целевом бине, дающим RMS = amp в зоне 1.0x.
    fn spectrum(amp: f64) -> Vec<Complex<f32>> {
        let mut s = vec![Complex::new(0.0f32, 0.0); N_FFT / 2];
        let c = (amp / (2.0f64.sqrt() / N_FFT as f64)) as f32;
        s[TARGET_INDEX] = Complex::new(c, 0.0);
        s
    }
    fn filter(q_time: f64, threshold: f64, hold_s: f64, sigma_min_rel: f64, dt_nom: f64) -> KalmanFilter {
        filter_with_retained(q_time, threshold, hold_s, sigma_min_rel, dt_nom, Retained::default())
    }
    fn filter_with_retained(q_time: f64, threshold: f64, hold_s: f64, sigma_min_rel: f64, dt_nom: f64, retained: Retained) -> KalmanFilter {
        let dbg = Dbg::own("KalmanFilter-test");
        let retain = Arc::new(Retain::mock(&dbg, []));
        KalmanFilter::new(
            &dbg, "1x", q_time, threshold, hold_s, sigma_min_rel, dt_nom,
            retained, retain,
            OrderZone::new(Order(1.0), 0.05, 3, N_FFT, 64),
            ShortSigma::new(10.0 * dt_nom, f64::NAN),
        )
    }
    /// Гоняет фильтр от from_s до to_s с шагом dt_s, амплитуда — amp_at(t).
    /// Возвращает метки времени и значения публикаций в history.
    fn run(filter: &KalmanFilter, from_s: f64, to_s: f64, dt_s: f64, amp_at: &dyn Fn(f64) -> f64) -> Vec<(f64, f64)> {
        let mut pubs = Vec::new();
        let mut t = from_s;
        while t < to_s {
            if let Some(rms) = filter.eval(&spectrum(amp_at(t)), t) {
                pubs.push((t, rms.0));
            }
            t += dt_s;
        }
        pubs
    }
    /// p_pred = p + q_time·dt: дополнительная секунда dt даёт дополнительный прирост p на q_time.
    #[test]
    fn dt_scales_process_noise() {
        // retained.p около равновесного и σ_eff² = 1 (sigma_min_rel = 0.01 от x = 100)
        // доминирует над p → gain ≈ 0, новое p ≈ pred_p = p + q_time·dt
        let retained = Retained { x_hat: 100.0, p: 1e-4, ts: 0, history_baseline: f64::NAN, since_when_above: f64::NAN };
        let q_time = 1e-8;
        let f1 = filter_with_retained(q_time, 0.5, 0.0, 0.01, 1.0, retained);
        f1.eval(&spectrum(100.0), 1000.0);
        f1.eval(&spectrum(100.0), 1001.0); // dt = 1 с
        let p1 = f1.p.load();
        let f2 = filter_with_retained(q_time, 0.5, 0.0, 0.01, 1.0, retained);
        f2.eval(&spectrum(100.0), 1000.0);
        f2.eval(&spectrum(100.0), 1002.0); // dt = 2 с
        let p2 = f2.p.load();
        let extra = p2 - p1;
        // Допуск 1% подобран под константы теста (gain ≈ 0, p ≈ pred_p): теоретически
        // extra = q_time·(1 − 2·p₀) при данных q и σ_eff². Ловит ошибки масштабирования
        // dt, а не точность f64; при смене констант теста допуск пересмотреть.
        assert!(
            (extra - q_time).abs() < q_time * 0.01,
            "прирост p за лишнюю секунду dt: {extra}, ожидалось q_time = {q_time}"
        );
    }
    /// Выдержка history: до истечения срока публикаций нет, после — ровно одна.
    #[test]
    fn history_hold_requires_real_time() {
        let f = filter(Q_TIME, THRESHOLD, 86_400.0, SIGMA_MIN_REL, DT_NOM);
        let step_amp = |t: f64| if t >= 43_200.0 { 105.0 } else { 100.0 };
        // ступенька просуществовала 0.9 суток < выдержки → публикаций нет
        let pubs_early = run(&f, 0.0, 43_200.0 + 0.9 * 86_400.0, DT_NOM, &step_amp);
        assert!(pubs_early.is_empty(), "публикация раньше выдержки: {pubs_early:?}");
        // досимулируем до 1.3 суток после ступеньки → ровно одна публикация
        let pubs_late = run(&f, 43_200.0 + 0.9 * 86_400.0, 43_200.0 + 1.3 * 86_400.0, DT_NOM, &step_amp);
        assert_eq!(pubs_late.len(), 1, "ожидалась ровно одна публикация после выдержки: {pubs_late:?}");
    }
    /// Выдержка history как в imb_context (ТЗ: ступенька 3 суток не попадает).
    /// 3 суток + запас 12 ч: фильтр реагирует на ступеньку с лагом (~1.1 ч до
    /// пересечения порога + ~1.8 ч хвоста возврата), суммарно активный триггер
    /// ≈ 72.8 ч — больше сырых 72 ч. Подтверждено тестом
    /// `step_3_days_with_3_days_hold_publishes` ниже.
    const HOLD_S: f64 = 3.5 * 24.0 * 3600.0;
    /// Прогрев перед ступенькой: baseline фильтра должен установиться на 100.
    /// Без прогрева ступенька сольётся с первичной инициализацией (baseline = NaN
    /// на первом вызове) и тест проверял бы не сценарий ТЗ.
    const WARMUP_S: f64 = 10.0 * 24.0 * 3600.0;
    /// ТЗ v2.0 разд. 7: ступенька 3 дня — не должна попасть в history.
    /// Честный сценарий: прогрев на 100, ступенька +5% ровно 3 суток, возврат на 100.
    #[test]
    fn step_3_days_not_in_history() {
        let f = filter(Q_TIME, THRESHOLD, HOLD_S, SIGMA_MIN_REL, DT_NOM);
        let step_end = WARMUP_S + 3.0 * 24.0 * 3600.0;
        let amp = move |t: f64| if t < WARMUP_S { 100.0 } else if t < step_end { 105.0 } else { 100.0 };
        let pubs = run(&f, 0.0, step_end + 24.0 * 3600.0, DT_NOM, &amp);
        assert!(pubs.is_empty(), "ступенька 3 дня попала в history: {pubs:?}");
    }
    /// ТЗ v2.0 разд. 7: ступенька 1 день — не должна попасть в history.
    /// Сценарий как в step_3_days_not_in_history, длительность ступеньки 24 ч.
    #[test]
    fn step_1_day_not_in_history() {
        let f = filter(Q_TIME, THRESHOLD, HOLD_S, SIGMA_MIN_REL, DT_NOM);
        let step_end = WARMUP_S + 24.0 * 3600.0;
        let amp = move |t: f64| if t < WARMUP_S { 100.0 } else if t < step_end { 105.0 } else { 100.0 };
        let pubs = run(&f, 0.0, step_end + 24.0 * 3600.0, DT_NOM, &amp);
        assert!(pubs.is_empty(), "ступенька 1 день попала в history: {pubs:?}");
    }
    /// Свидетельство необходимости запаса в HOLD_S: при выдержке ровно 3 суток
    /// честная ступенька 3 суток ПУБЛИКУЕТСЯ — лаг пересечения порога и хвост
    /// возврата растягивают активный триггер до ~73 ч. Если этот тест упал
    /// (фильтр стал заметно быстрее или медленнее), запас 12 ч в HOLD_S
    /// нужно пересмотреть по новой динамике.
    #[test]
    fn step_3_days_with_3_days_hold_publishes() {
        let hold = 3.0 * 24.0 * 3600.0;
        let f = filter(Q_TIME, THRESHOLD, hold, SIGMA_MIN_REL, DT_NOM);
        let step_end = WARMUP_S + hold;
        let amp = move |t: f64| if t < WARMUP_S { 100.0 } else if t < step_end { 105.0 } else { 100.0 };
        // ступенька + 6 ч после снятия: публикация ожидается на ~73.2 ч после начала
        let pubs = run(&f, 0.0, step_end + 6.0 * 3600.0, DT_NOM, &amp);
        assert!(
            !pubs.is_empty(),
            "ступенька 3 суток при hold = 3 суток не опубликовалась — запас в HOLD_S не обоснован"
        );
    }
    /// ТЗ v2.0 разд. 7: рампа 1.5% за 7 дней — должна попасть в history.
    /// Скорость рампы сохраняется, пока суммарный рост не перекроет порог 2%
    /// и выдержку 3.5 суток: пересечение +2% на ~9.3 сутках, публикация на ~12.9.
    #[test]
    fn ramp_1_5_percent_7_days_in_history() {
        let rate = 0.015 / (7.0 * 24.0 * 3600.0); // 1/с
        let f = filter(Q_TIME, THRESHOLD, HOLD_S, SIGMA_MIN_REL, DT_NOM);
        let amp = |t: f64| 100.0 * (1.0 + rate * t);
        let total = 15.0 * 24.0 * 3600.0;
        let pubs = run(&f, 0.0, total, DT_NOM, &amp);
        assert_eq!(pubs.len(), 1, "рампа 1.5%/7 дней: ожидалась одна публикация: {pubs:?}");
        let t_cross = 0.02 / rate;
        assert!(
            pubs[0].0 > t_cross + HOLD_S - 3600.0,
            "публикация раньше выдержки: t_pub={}, пересечение+выдержка≈{}",
            pubs[0].0, t_cross + HOLD_S
        );
    }
    /// ТЗ v2.0 разд. 7: независимость от оборотов — 6000 RPM (dt = 1.28 с) и
    /// 600 RPM (dt = 12.8 с) дают одинаковый отклик в пересчёте на секунды.
    #[test]
    fn independent_of_rpm() {
        let rate = 0.015 / (7.0 * 24.0 * 3600.0);
        let run_rpm = |dt: f64| {
            let f = filter(Q_TIME, THRESHOLD, HOLD_S, SIGMA_MIN_REL, dt);
            let amp = |t: f64| 100.0 * (1.0 + rate * t);
            run(&f, 0.0, 15.0 * 24.0 * 3600.0, dt, &amp)
        };
        let pubs_fast = run_rpm(1.28); // как 6000 RPM
        let pubs_slow = run_rpm(12.8); // как 600 RPM
        assert_eq!(pubs_fast.len(), 1, "быстрый вал: ожидалась одна публикация: {pubs_fast:?}");
        assert_eq!(pubs_slow.len(), 1, "медленный вал: ожидалась одна публикация: {pubs_slow:?}");
        // Постоянная времени дискретного Калмана с q_step = q_time·dt зависит
        // от dt как sqrt(dt): τ ≈ sqrt(R·dt/q_time). На разнице dt в 10 раз
        // моменты публикаций (пересечение +2% с учётом лага тренда) разъезжаются
        // на ~2.4 ч. Значения публикаций при этом совпадают (см. ниже).
        let diff = (pubs_fast[0].0 - pubs_slow[0].0).abs();
        assert!(diff < 4.0 * 3600.0, "моменты публикаций разошлись на {:.2} ч", diff / 3600.0);
        let rel = (pubs_fast[0].1 - pubs_slow[0].1).abs() / pubs_fast[0].1;
        assert!(rel < 0.01, "значения публикаций разошлись на {:.2}%", rel * 100.0);
    }
    /// q_time = 0 и retained = NaN: x_hat, p и уходящее в retain состояние конечны.
    #[test]
    fn zero_q_time_first_call_no_nan() {
        let f = filter(0.0, THRESHOLD, 0.0, 0.0, DT_NOM); // без пола σ: знаменатель 0/0
        assert!(f.eval(&spectrum(100.0), 1000.0).is_none());
        assert!(f.x_hat.load().is_finite(), "x_hat: {}", f.x_hat.load());
        assert!(f.p.load().is_finite(), "p: {}", f.p.load());
        for i in 1..10 {
            f.eval(&spectrum(100.0), 1000.0 + i as f64 * DT_NOM);
        }
        assert!(f.x_hat.load().is_finite() && f.p.load().is_finite());
    }
    /// NaN на входе не должен попадать в публикацию history и портить состояние:
    /// при history_hold_s = 0 битое измерение опубликовалось бы как Some(Rms(NaN)),
    /// а baseline превратился бы в NaN.
    #[test]
    fn nan_input_no_publication() {
        let f = filter(Q_TIME, THRESHOLD, 0.0, SIGMA_MIN_REL, DT_NOM); // hold = 0
        // прогрев: baseline установился на 100
        run(&f, 0.0, 3600.0, DT_NOM, &|_| 100.0);
        // NaN на входе: публикации нет, состояние конечно
        let t_nan = 3600.0;
        assert!(f.eval(&spectrum(f64::NAN), t_nan).is_none());
        assert!(f.x_hat.load().is_finite(), "x_hat после NaN: {}", f.x_hat.load());
        assert!(f.p.load().is_finite(), "p после NaN: {}", f.p.load());
        // честная ступенька после NaN публикуется, все значения конечны
        // (baseline не тронут битым измерением)
        let pubs = run(&f, t_nan + DT_NOM, t_nan + 8.0 * 3600.0, DT_NOM, &|_| 105.0);
        assert!(!pubs.is_empty(), "публикаций после NaN нет: {pubs:?}");
        assert!(
            pubs.iter().all(|(_, v)| v.is_finite()),
            "нефинитное значение в публикациях: {pubs:?}"
        );
    }
    /// now_ts = 0 — валидная метка: второй вызов должен получить реальный dt,
    /// а не default_dt_sec второй раз подряд (маркер первого вызова — NaN, не 0.0).
    #[test]
    fn zero_timestamp_second_dt_is_real() {
        let retained = Retained { x_hat: 100.0, p: 1e-4, ts: 0, history_baseline: f64::NAN, since_when_above: f64::NAN };
        let q = 1e-8;
        // фильтр с gain ≈ 0 (см. dt_scales_process_noise): p растёт по q_time·dt
        let f_far = filter_with_retained(q, 0.5, 0.0, 0.01, 1.0, retained);
        f_far.eval(&spectrum(100.0), 0.0); // первый вызов: dt = default_dt_sec = 1 с
        f_far.eval(&spectrum(100.0), 10.0); // второй: dt = 10 с
        let p_far = f_far.p.load();
        let f_near = filter_with_retained(q, 0.5, 0.0, 0.01, 1.0, retained);
        f_near.eval(&spectrum(100.0), 0.0);
        f_near.eval(&spectrum(100.0), 2.0); // второй: dt = 2 с
        let p_near = f_near.p.load();
        let extra = p_far - p_near;
        assert!(
            (extra - q * 8.0).abs() < q * 8.0 * 0.05,
            "второй dt при now_ts = 0 не реальный: прирост {extra}, ожидалось q·8 = {}",
            q * 8.0
        );
    }
    /// Отрицательный p из повреждённого retain-файла клампится в ноль:
    /// фильтр остаётся конечным и не расходится.
    #[test]
    fn negative_retained_p_is_clamped() {
        let retained = Retained { x_hat: 100.0, p: -1.0, ts: 0, history_baseline: f64::NAN, since_when_above: f64::NAN };
        let f = filter_with_retained(Q_TIME, THRESHOLD, 0.0, SIGMA_MIN_REL, DT_NOM, retained);
        f.eval(&spectrum(100.0), 1000.0);
        assert!(f.p.load().is_finite() && f.p.load() >= 0.0, "p: {}", f.p.load());
        assert!(f.x_hat.load().is_finite(), "x_hat: {}", f.x_hat.load());
    }
    /// Рестарт не сбрасывает начатую выдержку: history_baseline и since_when_above
    /// сохраняются в Retained и восстанавливаются в конструкторе — иначе рестарт
    /// за 1 ч до публикации отодвигал бы её ещё на 3.5 суток.
    #[test]
    fn restart_keeps_history_hold() {
        let hold = HOLD_S;
        let f1 = filter(Q_TIME, THRESHOLD, hold, SIGMA_MIN_REL, DT_NOM);
        // прогрев + ступенька; останавливаемся за 2 ч до истечения выдержки
        let step_at = 24.0 * 3600.0;
        let t1 = step_at + hold - 2.0 * 3600.0;
        let amp = move |t: f64| if t < step_at { 100.0 } else { 105.0 };
        let pubs1 = run(&f1, 0.0, t1, DT_NOM, &amp);
        assert!(pubs1.is_empty(), "публикация до рестарта: {pubs1:?}");
        // рестарт: новый фильтр из сохранённого состояния
        let saved = Retained {
            x_hat: f1.x_hat.load(),
            p: f1.p.load(),
            ts: 0,
            history_baseline: f1.history_baseline.load(),
            since_when_above: f1.since_when_above.load(),
        };
        assert!(saved.since_when_above.is_finite(), "выдержка не началась к моменту рестарта");
        let f2 = filter_with_retained(Q_TIME, THRESHOLD, hold, SIGMA_MIN_REL, DT_NOM, saved);
        let pubs2 = run(&f2, t1, t1 + 5.0 * 3600.0, DT_NOM, &amp);
        assert_eq!(pubs2.len(), 1, "после рестарта выдержка началась заново: {pubs2:?}");
    }
    /// Скачок часов назад: dt клампится, состояние остаётся конечным.
    #[test]
    fn clock_rollback_is_clamped() {
        let f = filter(Q_TIME, THRESHOLD, 0.0, SIGMA_MIN_REL, DT_NOM);
        f.eval(&spectrum(100.0), 100_000.0);
        f.eval(&spectrum(100.0), 50_000.0); // часы прыгнули назад
        assert!(f.x_hat.load().is_finite() && f.p.load().is_finite());
        f.eval(&spectrum(105.0), 50_004.65);
        assert!(f.x_hat.load().is_finite());
    }
    /// Дельта-запись на диск обновляется только при изменении выше порога.
    #[test]
    fn retain_store_only_on_threshold() {
        let f = filter(Q_TIME, THRESHOLD, 0.0, SIGMA_MIN_REL, DT_NOM);
        f.eval(&spectrum(100.0), 1000.0); // первичное сохранение
        let saved0 = f.last_saved_x_hat.load();
        assert!(saved0.is_finite());
        // колебания на ~0.1% — ниже порога 2%, запись не обновляется
        for i in 1..50 {
            let wobble = 0.001 * (i as f64 / 50.0 * std::f64::consts::TAU).sin();
            f.eval(&spectrum(100.0 * (1.0 + wobble)), 1000.0 + i as f64 * DT_NOM);
            assert_eq!(f.last_saved_x_hat.load(), saved0, "дельта-запись ниже порога на шаге {i}");
        }
        // ступенька +5%: при поле σ фильтр подтягивается с постоянной τ ≈ 1/gain
        // (~1600 шагов), первая реакция ещё ниже порога — запись не обновилась
        f.eval(&spectrum(105.0), 1000.0 + 50.0 * DT_NOM);
        assert_eq!(f.last_saved_x_hat.load(), saved0, "запись обновилась раньше порога");
        // прогоняем до сходимости — накопленное изменение превысило порог
        for i in 51..6000 {
            f.eval(&spectrum(105.0), 1000.0 + i as f64 * DT_NOM);
        }
        assert!(f.last_saved_x_hat.load() != saved0, "дельта-запись выше порога не выполнилась");
    }
}
