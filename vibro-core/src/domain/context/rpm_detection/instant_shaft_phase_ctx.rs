use std::collections::VecDeque;
use crate::{FSampleDec, Q_FACTOR_1, Q_FACTOR_2};
/// Результат вычисления фазового отсчёта с явной индикацией достоверности.
///
/// Используется вместо сырого `f64` или `Option<f64>` для семантического разделения
/// корректных измерений и ситуаций потери сигнала, деления на ноль или появления
/// нечисловых значений (`NaN`, `±∞`) на этапе демодуляции и фазовой обработки.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PhaseStatus {
    /// Достоверное значение фазы (обычно в радианах, в диапазоне `[-π, π]` или развёрнутое).
    Valid(f64),
    /// Недостоверный отсчёт (например, при слишком малой амплитуде сигнала или появлении `NaN`/`Inf`).
    Invalid,
}
//
impl PhaseStatus {
    /// Проверяет, содержит ли статус корректное значение фазы.
    ///
    /// # Возвращает
    /// `true`, если вариант равен [`PhaseStatus::Valid`], иначе `false`.
    #[inline]
    pub fn is_valid(&self) -> bool {
        matches!(self, PhaseStatus::Valid(_))
    }
    /// Извлекает числовое значение фазы, преобразуя статус в стандартный [`Option<f64>`].
    ///
    /// # Возвращает
    /// * `Some(v)` — если статус [`PhaseStatus::Valid()`].
    /// * `None` — если статус [`PhaseStatus::Invalid`].
    #[inline]
    pub fn value(self) -> Option<f64> {
        match self {
            PhaseStatus::Valid(v) => Some(v),
            PhaseStatus::Invalid => None,
        }
    }
    /// Конструирует [`PhaseStatus`] из сырого числа с плавающей точкой с проверкой на конечность.
    ///
    /// Отсеивает некорректные результаты вычислений с плавающей точкой (`NaN`, `f64::INFINITY`, `f64::NEG_INFINITY`).
    ///
    /// # Аргументы
    /// * `v` - Вычисленное значение фазы.
    ///
    /// # Возвращает
    /// * [`PhaseStatus::Valid()`], если `v.is_finite()` истинно.
    /// * [`PhaseStatus::Invalid`] в противном случае.
    #[inline]
    pub fn from_value(v: f64) -> Self {
        if v.is_finite() {
            PhaseStatus::Valid(v)
        } else {
            PhaseStatus::Invalid
        }
    }
}
/// Контекст и выходные буферы модуля вычисления мгновенной фазы вала.
///
/// Структура инкапсулирует массив рассчитанных абсолютных углов поворота вала. 
/// Выделение памяти под буфер происходит один раз на этапе инициализации DSP-конвейера, 
/// что гарантирует отсутствие задержек аллокации в процессе потоковой обработки.
pub struct InstantShaftPhaseCtx {
    /// Мгновенная физическая фаза (угол поворота) вала с флагом валидности.
    ///
    /// Каждый отсчёт — `PhaseStatus::Valid(f)`, где `f` нормализована в полуоткрытый
    /// интервал `[0, 2*PI)`, либо `PhaseStatus::Invalid` (фаза недостоверна: нефинитная,
    /// а в будущем — вне полосы по амплитуде/δ). Буфер полностью обновляется
    /// (очищается через `clear()`) на каждом вызове `eval` для текущего чанка данных.
    pub shaft_phase: Vec<PhaseStatus>,
    /// Развёрнутая (непрерывная) фаза вала, рад: `turns · 2π + shaft_phase`.
    /// Параллельна `shaft_phase`, очищается на каждом `eval`.
    /// Первый отсчёт после старта равен своей свёрнутой фазе (`turns = 0`).
    pub shaft_phase_unwrapped: Vec<PhaseStatus>,
    /// Признак завершения прогрева для каждого отсчёта пакета (параллелен `shaft_phase`).
    ///
    /// `false`, пока линия задержки `phi_delay` заполняется: первые `delay_samples`
    /// отсчётов после создания контекста или после [`Self::reset`]. В этих позициях
    /// `shaft_phase` и `shaft_phase_unwrapped` содержат `PhaseStatus::Invalid`.
    pub ready: Vec<bool>,
    /// Линия задержки фазы гетеродина `phi_het` (FIFO).
    ///
    /// Нужна, чтобы складывать `atan2` огибающей с фазой гетеродина того же момента времени:
    /// выход ФНЧ запаздывает на `delay_samples`, поэтому фаза гетеродина берётся с таким же
    /// запаздыванием. Длина очереди между вызовами `eval` равна `delay_samples` (после
    /// прогрева), хранится в контексте, чтобы переживать границы пакетов.
    /// Очищается в [`Self::reset`].
    pub phi_delay: VecDeque<f64>,
    /// Задержка выравнивания в отсчётах после децимации.
    ///
    /// Равна групповой задержке каскада ФНЧ на нулевой частоте
    /// `D = (1/Q1 + 1/Q2) / (2π·fc) · f_sample_dec` (см. `group_delay_samples`),
    /// около 1901 отсчёта при `fc = 3.5 Гц` и `f_sample_dec = 16 кГц`.
    /// Определяет латентность выхода: `shaft_phase[n]` относится к моменту
    /// `n − delay_samples`, то есть опаздывает на `delay_samples / f_sample_dec` секунд.
    /// `0` отключает задержку (все отсчёты сразу готовы).
    /// TODO(P0): `shaft_phase[k]` относится к моменту `k - D` (D ≈ 1901 отсч. @16 кГц
    /// ≈ 119 мс ≈ 38 000 сырых отсчётов АЦП ≈ 6 оборотов при 50 Гц). Чтобы сопоставить
    /// θ с сырым сэмплом x[k], нужно задерживать и сырой поток. Решение отложено до
    /// готовности [шага 3.5.](vibro-core/design/rpm-detection-v1.md)
    pub delay_samples: usize,
    /// Свёрнутая фаза последнего отсчёта прошлого пакета. `NaN` до первого отсчёта.
    pub prev_phase: f64,
    /// Накопленное число полных оборотов (со знаком). Целое, чтобы не терять точность `f64`
    /// на длинных прогонах.
    pub turns: i64,
}
//
impl InstantShaftPhaseCtx {
    /// Создает новый контекст модуля вычисления фазы с предварительным резервированием памяти.
    ///
    /// Выделение емкости (`with_capacity`) для выходного вектора исключает накладные расходы 
    /// процессора на динамическую реаллокацию памяти на куче (heap allocations) во время работы 
    /// высоконагруженного DSP-конвейера.
    ///
    /// # Аргументы
    /// * `chunk_size_dec` - Ожидаемое число отсчётов децимированного сигнала в одном пакете.
    ///   в отсчетах (используется для предрасчета размера буфера `shaft_phase`).
    pub fn new(chunk_size_dec: usize, f_cutoff: f64, f_sample_dec: FSampleDec<f64>) -> Self {
        let delay_samples = Self::group_delay_samples(f_cutoff, f_sample_dec);
        Self {
            shaft_phase: Vec::with_capacity(chunk_size_dec),
            shaft_phase_unwrapped: Vec::with_capacity(chunk_size_dec),
            ready: Vec::with_capacity(chunk_size_dec),
            phi_delay: VecDeque::with_capacity(delay_samples + chunk_size_dec + 1),
            delay_samples,
            prev_phase: f64::NAN,
            turns: 0,
        }
    }
    /// Групповая задержка каскада на нулевой частоте, в отсчётах после децимации.
    /// D = (1/Q1 + 1/Q2) / (2π·fc) · f_sample_dec  (производная ФЧХ по ω при ω → 0).
    pub fn group_delay_samples(f_cutoff: f64, f_sample_dec: FSampleDec<f64>) -> usize {
        assert!(f_cutoff.is_finite() && f_cutoff > 0.0, "f_cutoff {} должна быть > 0", f_cutoff);
        assert!(f_sample_dec.value().is_finite() && f_sample_dec.value() > 0.0, "f_sample_dec {} должна быть > 0", f_sample_dec.value());
        let tau = (1.0 / Q_FACTOR_1 + 1.0 / Q_FACTOR_2) / (2.0 * std::f64::consts::PI * f_cutoff);
        (tau * f_sample_dec.value()).round() as usize
    }
    /// Сброс при потере сигнала / переходе в Acquisition.
    pub fn reset(&mut self) {
        self.phi_delay.clear();
        self.prev_phase = f64::NAN;
        self.turns = 0;
    }
}
//
impl Default for InstantShaftPhaseCtx {
    /// Создает пустой контекст модуля вычисления мгновенной фазы вала со значениями по умолчанию.
    /// 
    /// Выходной вектор инициализируется с нулевой емкостью без выделения памяти на куче. 
    /// Для промышленной потоковой обработки рекомендуется использовать метод `new` во избежание 
    /// динамических реаллокаций памяти в "горячем" цикле расчетов.
    fn default() -> Self {
        Self {
            shaft_phase: Vec::new(),
            shaft_phase_unwrapped: Vec::new(),
            ready: Vec::new(),
            phi_delay: VecDeque::new(),
            delay_samples: 0,
            prev_phase: f64::NAN,
            turns: 0,
        }
    }
}
