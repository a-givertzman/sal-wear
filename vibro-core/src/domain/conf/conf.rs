use std::ops::{Bound, RangeBounds};
use serde::{Deserialize, Deserializer, Serialize};

use crate::FSample;

/// Главная конфигурация конвейера обработки вибросигнала.
/// Инкапсулирует базовые аппаратные константы, параметры сетки и границы фильтров.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conf {
    /// # Параметры сбора сырых данных с АЦП
    pub adc: HardwareConf,
    /// Параметры цифровой обработки и виброаналитики
    pub analysis: AnalysisConf,
}

/// ### Параметры цифровой обработки и виброаналитики
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct AnalysisConf {
    pub order_tracking: OrderTrackingConf,
    /// Частотные диапазоны для детекторов.
    pub bands: BandsConf,
    /// Параметры определения RPM и фазы вала
    #[serde(default)]
    pub rpm_detection: RpmDetectionConf,
    /// Параметры банка фильтров Калмана долгосрочных трендов порядков
    #[serde(default)]
    pub kalman: KalmanConf,
}
impl AnalysisConf {
    /// ### Плотность угловой дискретизации (сэмплов на оборот).
    /// 
    /// Количество отсчетов (сэмплов), фиксируемых или рассчитываемых
    /// за один полный оборот ротора (на 2π радиан).
    /// 
    /// По аналогии с временным доменом (где есть частота дискретизации `Fs` в Гц),
    /// этот параметр является "угловой частотой дискретизации" и измеряется в отсчетах на оборот.
    /// 
    /// Согласно теореме Найквиста-Котельникова, должен быть как минимум в 2 раза
    /// (на практике с учетом спада фильтра — в 2.56 раза) больше, чем `max_order`.
    ///
    /// Автоматически округляется до ближайшей большей степени двойки.
    #[inline]
    pub fn samples_per_rev(&self) -> usize {
        match self.order_tracking.samples_per_rev {
            Some(ppt) => {
                // log::debug!("AngularConf.samples_per_rev | Manually specified: {}", ppt);
                ppt
            }
            None => {
                let min_points = (self.order_tracking.max_order * 2.5).ceil() as usize;
                let ppt = min_points.next_power_of_two();
                log::debug!("AngularConf.samples_per_rev | Auto calculated: {}", ppt);
                ppt
            }
        }
    }
    /// ### Длина окна FFT анализа, выраженная в количестве полных оборотов вала.
    /// 
    /// Теоретически показывает, за какой угловой интервал (`2π x N_rev` радиан)
    /// собираются данные для выполнения одного БПФ. Зависит исключительно от
    /// требуемого разрешения спектра. Округление до ближайшей степени двойки
    /// необходимо для оптимизации алгоритма FFT.
    #[inline]
    pub fn fft_turns(&self) -> usize {
        let min_turns = (1.0 / self.order_tracking.order_resolution).ceil() as usize;
        min_turns.next_power_of_two()
    }
    /// Вычисляет угловой шаг в радианах.
    /// ### Шаг угловой сетки (дискрет угла) в радианах.
    /// 
    /// Величина изменения фазового угла ротора между двумя соседними ресемплированными
    /// отсчетами в угловом домене. Вычисляется как `Δtheta = 2π / N_rev`.
    /// В Order Tracking этот шаг является строго константным, в отличие от временного шага Δt,
    /// который при изменении скорости вращения постоянно меняется.
    #[inline]
    pub fn angular_step_rad(&self) -> f64 {
        std::f64::consts::TAU / (self.samples_per_rev() as f64)
    }
    /// ### Размер FFT выборки (длина буфера) для спектрального анализа в угловой области.
    /// 
    /// Общее количество эквидистантных по углу отсчетов, подаваемых на вход БПФ.
    /// Равен произведению количества точек на оборот на количество оборотов в окне.
    /// Является прямым аналогом размера БПФ временного сигнала (N_fft).
    ///
    /// **Пример математического расчета*
    /// - Требуемое разрешение `ΔO = 0.01` порядка
    /// - Минимально необходимое число точек: `Nmin = Nrev / ΔO = 64 / 0.01 = 6400` отсчетов.
    /// - Для эффективной FFT значение округляется вверх до ближайшей степени двойки через `next_power_of_two()`.
    /// - Если заданный размер окна: `Nfft = 8192` точки.
    /// - При этом реальное разрешение спектра составляет `ΔO = 64 / 8192 ≈ 0.0078` порядка 
    /// - Данные накапливаются за `≈128` полных оборотов ротора.
    #[inline]
    pub fn n_fft(&self) -> usize {
        self.samples_per_rev() * self.fft_turns()
    }
}

/// Аппаратные параметры источника данных.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct HardwareConf {
    /// Возвращает базовую частоту дискретизации в Гц.
    pub sample_rate_hz: f64,
    /// Возвращает размер пакета данных, поступающего из АЦП.
    pub chunk_size: usize,
    /// Постоянная составляющая сигнала.
    pub dc_offset: f64,
}

/// ### Настройки углового домена (Order Tracking).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct OrderTrackingConf {
    /// ### Максимальный порядок (кратность частоты вращения), до которого производится спектральный анализ.
    /// 
    /// Определяет верхнюю границу частотного диапазона в угловой области.
    /// По теории синхронного накопления и Order Tracking, он напрямую связан с максимальной
    /// анализируемой физической частотой:
    /// ```text
    ///     F_max [Гц] = max_order * (RPM / 60).
    /// ```
    /// Например при 3000 об/мин (50 Гц) и max_order = 100, спектр покроет полосу от 0 до 5 кГц.
    /// Или max_order = 300 покроет полосу от 0 до 15 кГц.
    pub max_order: f32,
    /// ### Требуемая спектральное разрешение в угловом домене.
    /// 
    /// Шаг между соседними спектральными линиями.
    /// Определяет способность алгоритма разделять близко расположенные по частоте дефекты
    /// (например, отличить гармонику вала от близкой частоты перекатывания подшипника).
    /// 
    /// Физически равен единице, деленной на количество полных оборотов в окне БПФ:
    /// ```text
    ///     ΔO = 1 / N_rev.
    /// ```
    /// Например, шаг 0.05 порядка создаст на графике "бины" 0.00, 0.05, 0.10 и т.д.
    /// Это позволит отличить дефект на 4.20X от шума на 4.25X.
    pub order_resolution: f32,
    /// ### Плотность угловой дискретизации (сэмплов на оборот).
    /// 
    /// Количество отсчетов (сэмплов), фиксируемых или рассчитываемых
    /// за один полный оборот ротора (на 2π радиан).
    /// 
    /// По аналогии с временным доменом (где есть частота дискретизации `Fs` в Гц),
    /// этот параметр является "угловой частотой дискретизации" и измеряется в отсчетах на оборот.
    /// 
    /// Согласно теореме Найквиста-Котельникова, должен быть как минимум в 2 раза
    /// (на практике с учетом спада фильтра — в 2.56 раза) больше, чем `max_order`.
    samples_per_rev: Option<usize>,
}

/// ### Параметры банка фильтров Калмана долгосрочных трендов порядков.
/// Все величины нормированы по времени (секунды), а не по числу измерений:
/// FFT-окна закрываются по оборотам вала, поэтому шаг измерений плавает
/// (1.28…12.8 с между 6000 и 600 RPM), а поведение фильтра должно быть
/// одинаковым в секундах на любых оборотах.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct KalmanConf {
    /// Скорость естественного старения процесса за 1 секунду, [RMS²/с].
    /// pred_p = p + q_time·dt. Эквивалент прежнего q = 1e-7/измерение при номинальном
    /// шаге 4.65 с (128 оборотов при 1650 RPM): q_time = q / t_step.
    pub q_time: f64,
    /// Минимальное СКО измерения в долях от RMS: σ_min = sigma_min_rel·|z|.
    /// Пол измерения σ_eff = max(ShortSigma, σ_min).
    pub sigma_min_rel: f64,
    /// Окно краткосрочной оценки σ (ShortSigma), секунды.
    /// Должно быть в 1.5–2 раза длиннее типичного переходного процесса (пуска/выбега).
    pub window_sec: f64,
    /// Порог изменения тренда для дельта-записи на диск и публикации в history
    /// (в долях).
    pub saving_threshold: f64,
    /// Выдержка подтверждения тренда перед публикацией в history, секунды.
    /// ТЗ: ступенька 3 суток не должна попасть в history. Фильтр реагирует на
    /// ступеньку не мгновенно: лаг пересечения порога (~1.1 ч) + хвост возврата
    /// после снятия ступеньки (~1.8 ч) растягивают активный триггер до ~72.8 ч —
    /// больше сырых 3 суток.
    pub history_hold_s: f64,
    /// Номинальный шаг фильтрации (секунды) для первого вызова после старта,
    /// когда предыдущая метка времени ещё не известна. Дальше dt всегда считается
    /// по меткам времени. Передаёт шаг FFT-окна при номинальных оборотах механизма.
    pub default_dt_sec: f64,
}
impl Default for KalmanConf {
    fn default() -> Self {
        Self {
            q_time: 1e-7 / 4.65,
            sigma_min_rel: 0.005,
            window_sec: 10.0 * 4.65,
            saving_threshold: 0.02,
            history_hold_s: 3.5 * 24.0 * 3600.0,
            default_dt_sec: 4.65,
        }
    }
}

/// Границы частотных диапазонов для фильтрации и анализа.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct BandsConf {
    /// Границы низкочастотной зоны в порядках (Orders).
    #[serde(deserialize_with = "parse_range")]
    pub low_order: (Bound<f32>, Bound<f32>),
    /// Верхняя граница среднего диапазона в Герцах (нижняя определяется порядками).
    #[serde(deserialize_with = "parse_range")]
    pub mid_hz: (Bound<f32>, Bound<f32>),
    /// Границы высокочастотной зоны в Герцах.
    #[serde(deserialize_with = "parse_range")]
    pub high_hz: (Bound<f32>, Bound<f32>),
}
impl BandsConf {
    /// Возвращает верхнюю границу для ФНЧ в порядках (Orders).
    pub fn low_cutoff_order(&self) -> f32 {
        self.low_range_orders().1
    }
    /// Возвращает границы низкочастотной зоны в порядках (Orders).
    pub fn low_range_orders(&self) -> (f32, f32) {
        let (start, end) = extract_bounds(&(self.low_order));
        (start.unwrap(), end.unwrap())
    }
    /// Возвращает границы высокочастотной зоны в Герцах.
    pub fn high_range_hz(&self) -> (f32, f32) {
        let (start, end) = extract_bounds(&(self.high_hz));
        (start.unwrap(), end.unwrap())
    }
    /// Возвращает верхнюю границу среднего диапазона в Герцах (нижняя определяется порядками).
    pub fn mid_range_max_hz(&self) -> f32 {
        let (_, end) = extract_bounds(&(self.mid_hz));
        end.unwrap()
    }
}
fn extract_bounds<T: Clone>(range: &(Bound<T>, Bound<T>)) -> (Option<T>, Option<T>) {
    let f = |b: Bound<&T>| match b {
        Bound::Included(v) | Bound::Excluded(v) => Some(v.clone()),
        Bound::Unbounded => None,
    };
    (f(range.start_bound()), f(range.end_bound()))
}
fn parse_range<'de, D>(deserializer: D) -> Result<(Bound<f32>, Bound<f32>), D::Error>
where
    D: Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    // Разделяем строку по разделителю ".."
    let (low_str, high_str) = s.split_once("..").ok_or_else(|| {
        serde::de::Error::custom(format!("Неверный формат диапазона: '{}'. Ожидалось 'start..end'", s))
    })?;
    let low_str = low_str.trim(); 
    let high_str = high_str.trim(); 
    let start = if low_str.is_empty() {
        Bound::Unbounded
    } else {
        let val = low_str.parse::<f32>().map_err(serde::de::Error::custom)?;
        Bound::Included(val)
    };
    let end = if high_str.is_empty() {
        Bound::Unbounded
    } else {
        let val = high_str.parse::<f32>().map_err(serde::de::Error::custom)?;
        Bound::Excluded(val)
    };
    Ok((start, end))
}

///
/// Параметры определения RPM и фазы вала
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct RpmDetectionConf {
    /// Частота дискретизации после децимации, к которой стремимся, Гц.
    /// Коэффициент децимации M = ⌊f_sample / f_sample_dec_target⌋. По умолчанию 16000.
    pub f_sample_dec_target_hz: f64,
    /// |ḟ|_max: максимальная скорость изменения частоты вала, Гц/с.
    pub max_freq_rate_hz_s: f64,
    /// τ_net: задержка сетевого RPM, с.
    pub tau_net_s: f64,
    /// T_update: период обновления сетевого RPM, с.
    pub t_update_s: f64,
    /// |Δf_net|: максимальная ошибка сетевого RPM, Гц.
    pub delta_f_net_hz: f64,
    /// B_запас: запас по полосе, Гц.
    pub band_margin_hz: f64,
    /// Оборотов вала в окне усреднения δ.
    pub refinement_revs_per_window: f64,
    /// Доля δ, переносимая в f_het за окно (0.0 — коррекция выключена).
    pub refinement_correction_gain: f64,
    /// Минимальная длина окна уточнения, сэмплов.
    pub refinement_min_window_samples: usize,
    /// Глубина истории сигнала для режима захвата, секунды (ТЗ: 0.5..2 с).
    /// Разрешение по частоте сетки Герцеля ~1/T.
    pub capture_history_s: f64,
    /// Число шагов сетки Герцеля в одну сторону от центра (всего точек: 2N+1).
    pub search_steps: usize,
}
impl RpmDetectionConf {
    /// Коэффициент децимации M = ⌊f_sample / f_sample_dec_target⌋.
    pub fn decimation_factor(&self, f_sample: FSample<f64>) -> usize {
        let m = (f_sample.value() / self.f_sample_dec_target_hz).floor() as usize;
        assert!(m >= 1, "f_sample ({}) меньше целевой f_sample_dec ({})", f_sample.value(), self.f_sample_dec_target_hz);
        m
    }
    /// Полная полоса слежения B, Гц
    /// B ≥ |ḟ|_max·(τ_net + T_update) + |Δf_net| + B_запас.
    pub fn tracking_band_hz(&self) -> f64 {
        let b = self.max_freq_rate_hz_s * (self.tau_net_s + self.t_update_s)
            + self.delta_f_net_hz + self.band_margin_hz;
        assert!(b > 0.0); 
        return b
    }
    /// Частота среза одного ФНЧ: B/2.
    pub fn tracking_cutoff_hz(&self) -> f64 { self.tracking_band_hz() / 2.0 }
}
impl Default for RpmDetectionConf {
    fn default() -> Self {
        Self { 
            f_sample_dec_target_hz: 16000.0, 
            max_freq_rate_hz_s: 2.0, 
            tau_net_s: 0.5, 
            t_update_s: 0.5, 
            delta_f_net_hz: 3.0, 
            band_margin_hz: 2.0,
            refinement_revs_per_window: 4.0,
            refinement_correction_gain: 0.25,
            refinement_min_window_samples: 64,  
            capture_history_s: 1.0,
            search_steps: 10,  
        }
    }
}

///
/// Basic Tests
#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;
    /// Тестирование контрактов конфигурации.
    /// Проверяет правильность вычисления внутренних констант для FFT и ресемплинга.
    #[test]
    fn test_conf_contracts() {
        // Допустим, samples_per_rev = 256 и fft_revolutions = 32 
        let conf: AnalysisConf = serde_yaml::from_str(r#"
            order-tracking:
                max-order: 100              # Максимальный порядок (кратность частоты вращения), до которого производится спектральный анализ.
                order-resolution: 0.05      # Требуемая спектральное разрешение в угловом домене.
                # samples-per-rev: 256      # Плотность угловой дискретизации (сэмплов на оборот).
            bands:
                low-order: 0.5..10.0
                mid-hz: ..5000
                high-hz: 5000..10000
        "#).unwrap();
        // Шаг угла должен вычисляться в f64
        let expected_step = 2.0 * PI / 256.0;
        assert!((conf.angular_step_rad() - expected_step).abs() < 1e-12);
        // Буфер FFT должен математически гарантированно быть 8192
        assert_eq!(conf.n_fft(), 8192);
    }
    /// Секция `kalman:`: при отсутствии в yaml применяются defaults,
    /// при указании — значения из конфига.
    #[test]
    fn test_kalman_conf() {
        let conf: AnalysisConf = serde_yaml::from_str(r#"
            order-tracking:
                max-order: 100
                order-resolution: 0.01
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
        "#).unwrap();
        // Defaults без секции (совпадают с прежними захардкоженными значениями)
        let kalman = &conf.kalman;
        assert_eq!(kalman.q_time, 1e-7 / 4.65);
        assert_eq!(kalman.sigma_min_rel, 0.005);
        assert_eq!(kalman.window_sec, 10.0 * 4.65);
        assert_eq!(kalman.saving_threshold, 0.02);
        assert_eq!(kalman.history_hold_s, 3.5 * 24.0 * 3600.0);
        assert_eq!(kalman.default_dt_sec, 4.65);
        // Собственные значения из yaml
        let conf: AnalysisConf = serde_yaml::from_str(r#"
            order-tracking:
                max-order: 100
                order-resolution: 0.01
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
            kalman:
                q-time: 2.15e-8
                sigma-min-rel: 0.005
                window-sec: 46.5
                saving-threshold: 0.02
                history-hold-s: 302400.0
                default-dt-sec: 4.65
        "#).unwrap();
        assert_eq!(conf.kalman.q_time, 2.15e-8);
        assert_eq!(conf.kalman.history_hold_s, 302400.0);
    }
}