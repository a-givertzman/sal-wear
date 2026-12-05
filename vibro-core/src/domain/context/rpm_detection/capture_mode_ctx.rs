use std::collections::VecDeque;
/// Контекст и состояние алгоритма в режиме захвата (Capture Mode).
///
/// Данная структура хранит конфигурационные параметры и текущие результаты сканирования
/// частотной сетки, когда система теряет синхронизацию фазы (например, при старте,
/// потере сигнала 1X или устаревании сетевых данных RPM).
///
/// Контекст используется для грубого поиска пика фильтрами Герцеля в окрестности f
/// и последующего точного восстановления фазы через параболическую интерполяцию.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureModeCtx {
    /// Точная вычисленная частота f_het после параболической интерполяции.
    pub f_het: Option<f64>,
    /// Полуширина окна поиска вокруг базовой частоты гетеродина f в Герцах.
    /// Определяет границы сканирования: f - delat_F, f + delta_F
    pub search_half_window_hz: f64,
    /// Количество шагов сканирования сетки Герцеля в одну сторону от центра.
    /// Общее число расчетных точек (бинов) на сетке равно `(search_steps * 2) + 1`.
    pub search_steps: usize,
    /// Кольцевой буфер истории децимированного сигнала для сетки Герцеля (шаг 3.5).
    /// Наполняется на каждом чанке, чтобы на момент аварии в нем было 0.5-2 с данных.
    pub signal_buffer: VecDeque<f64>,
    /// Размер окна истории, сэмплов (0.5-2 с при f_sample_dec)
    pub buffer_len: usize,
    /// Флаг, указывающий, что в текущем цикле была успешно найдена и обновлена точная частота.
    pub is_updated: bool,
    /// Кандидаты на подтверждение: частоты пика, прошедшие гейт, на двух
    /// последних чанках. Устойчивость: f_het публикуется,
    /// только если пик повторился ТРИ чанка подряд в пределах CONFIRM_TOL_HZ.
    pub candidate_streak: VecDeque<f64>,
}
//
impl CaptureModeCtx {
    /// Создает новый контекст режима захвата с заданными параметрами частотной сетки.
    ///
    /// # Аргументы
    /// * `half_window` — Полуширина диапазона поиска в Гц ($\pm \Delta F$).
    /// * `search_steps` — Количество шагов сканирования в одну сторону (минумум 1).
    /// * `buffer_len` - Размер окна истории в сэмплах
    ///   (например 1.0 с при 16 кГц -> 16000). Чем длиннее окно, тем точнее
    ///   суббинная оценка частоты и устойчивее к шуму (разрешение ~1/T).
    pub fn new(half_window: f64, search_steps: usize, buffer_len: usize) -> Self {
        Self {
            f_het: None,
            search_half_window_hz: half_window.abs(),
            search_steps: search_steps.max(1),
            is_updated: false,
            buffer_len,
            signal_buffer: VecDeque::with_capacity(buffer_len + 1),
            candidate_streak: VecDeque::new(),
        }
    }
    ///
    /// Вычисляет дискретное расстояние (разрешение) между соседними узлами сетки поиска ($\Delta f$).
    #[inline]
    pub fn resolution_step(&self) -> f64 {
        if self.search_steps > 0 {
            self.search_half_window_hz / (self.search_steps as f64)
        } else {
            0.0
        }
    }
}
//
impl Default for CaptureModeCtx {
    /// Инициализирует контекст со стабильными консервативными параметрами по умолчанию.
    /// 
    /// По умолчанию: f_het = 0.0, окно поиска 2.0 Гц, 5 шагов в каждую сторону 
    /// (шаг сетки delta_f = 0.4 Гц, всего 11 расчетных точек).
    fn default() -> Self {
        Self {
            f_het: None,
            search_half_window_hz: 2.0,
            search_steps: 5,
            is_updated: false,
            buffer_len: 16000,
            signal_buffer: VecDeque::with_capacity(16000 + 1),
            candidate_streak: VecDeque::new(),
        }
    }
}
