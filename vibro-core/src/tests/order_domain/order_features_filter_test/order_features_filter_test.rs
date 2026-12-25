use crate::{
    Conf, Eval, ImbContext, OrderFeatureFilter, Pass, Retain,
    tests::order_domain::order_features_filter_test::entities::{
        ImpulseShape, SpectralDisturbance, SpectrumModel,
    },
};
use debugging::session::debug_session::{
    DebugSession, 
    LogLevel
};
use rustfft::num_complex::Complex;
use sal_core::dbg::Dbg;
use sal_sync::services::Service;
use std::sync::Arc;
use chrono::{Duration, Utc};
/// Шаг времени фильтра Калмана (не кадр АЦП!).
/// fft_turns = next_pow2(ceil(1 / order_resolution))
/// f_step = rpm / (60 * fft_turns)   [шагов/с]
/// T_step = 1 / f_step               [с/шаг]
fn compute_t_step(order_resolution: f64, rpm: f64) -> f64 {
    let raw = (1.0 / order_resolution).ceil() as u64;
    let fft_turns = raw.next_power_of_two() as f64;
    let f_step = rpm / (60.0 * fft_turns);
    1.0 / f_step
}

#[test]
fn order_features_filter_stationary_test() {
    DebugSession::new().filter(LogLevel::Debug).init();
    let dbg = Dbg::own("OrderFeaturesFilter-test");
    // ===================== МАСШТАБ =====================
    const ORDER_RESOLUTION: f64 = 0.01;
    const RPM: f64 = 1650.0;
    const FULL_TEST_DAYS: f64 = 30.0;
    let t_step = compute_t_step(ORDER_RESOLUTION, RPM);
    let total_frames = ((FULL_TEST_DAYS * 24.0 * 3600.0) / t_step).round() as u64;
    // ===================== ФИЗИЧЕСКИЕ ПАРАМЕТРЫ =====================
    const A0: f64 = 200.0;
    const TARGET_ORDER: f64 = 1.0;
    const TREND_GROWTH: f64 = 1.015; // ожидаемый рост тренда за весь тест
    const F_SAMPLE: u64 = 320_000;
    const WINDOW: usize = 10000;
    const Q: f64 = 1e-15;
    let trend_multiplier = TREND_GROWTH.powf(1.0 / total_frames as f64);
    let conf: Conf = serde_yaml::from_str(&format!(
        r#"
        adc:
            sample-rate-hz: {F_SAMPLE}
            chunk-size: 512
            dc-offset: 2047.5
        analysis:
            order-tracking:
                max-order: 100
                order-resolution: {ORDER_RESOLUTION}
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
    "#
    )).unwrap();
    let target_bin_idx = (TARGET_ORDER * conf.analysis.fft_turns() as f64).round() as usize;
    let num_bins = conf.analysis.n_fft() / 2;
    // ===================== КОНФИГУРАЦИЯ ПОМЕХ =====================
    let mut spectrum_model = SpectrumModel::new(A0, total_frames, target_bin_idx, num_bins, trend_multiplier, 0.0);
    // Короткий пуск на целевом бине
    spectrum_model.add_target_disturbance(SpectralDisturbance {
        start_frame: total_frames / 4,
        duration_frames: 3,
        amplitude_factor: 5.0,
        shape: ImpulseShape::Rectangular,
    });
    // Длительность 8-часовой помехи в шагах фильтра
    let hours_8_in_frames = ((8.0 * 3600.0) / t_step).round() as u64;
    // 8-часовая помеха на целевом бине
    spectrum_model.add_target_disturbance(SpectralDisturbance {
        start_frame: total_frames / 2,
        duration_frames: hours_8_in_frames,
        amplitude_factor: 2.0,
        shape: ImpulseShape::Rectangular,
    });
    // Постоянная помеха на соседнем бине
    spectrum_model.add_out_of_band_disturbance(target_bin_idx + 2, SpectralDisturbance {
        start_frame: 0,
        duration_frames: total_frames,
        amplitude_factor: 0.5,
        shape: ImpulseShape::Rectangular,
    });
    // ===================== СИМУЛЯЦИЯ =====================
    let mut fft_window: Vec<Complex<f32>> = Vec::with_capacity(num_bins);
    let order_features_filter = OrderFeatureFilter::new(&dbg, conf.analysis.n_fft(), 0.02454, Pass::new());
    let retain = Arc::new(Retain::mock(&dbg, []));
    retain.run().unwrap();
    // Параметры фильтра переведены во временную область:
    // window_sec/q_time — эквиваленты старых WINDOW/Q при шаге t_step,
    // history_hold_s = 0.0 — выдержка отключена, публикации как раньше
    // (иначе assert'ы про момент срабатывания сломались бы на выдержке).
    let window_sec = WINDOW as f64 * t_step;
    let q_time = Q / t_step;
    let mut i_ctx = ImbContext::new_with_params(
        &dbg,
        conf.analysis.samples_per_rev(),
        conf.analysis.n_fft(),
        conf.adc.chunk_size,
        retain.clone(),
        window_sec,
        q_time,
        0.0,   // sigma_min_rel: как было при калибровке теста (без пола)
        0.01,  // saving_threshold: как было при калибровке теста
        0.0,   // history_hold_s = 0.0 — выдержка отключена, публикации как раньше
        t_step,
    );
    // Единственный результат — все реальные срабатывания saving_threshold
    let mut result: Vec<(u64, f64)> = Vec::new();
    let mut all_order_ids: Vec<String> = Vec::new(); // для проверки 1 — собираем ВСЕ order_id, что вообще срабатывали
    let t0 = Utc::now();
    for i in 0..total_frames {
        spectrum_model.generate_frame(i, &mut fft_window);
        i_ctx.fft_window = fft_window;
        i_ctx.fft_updated = true; // тест подменяет fft_window напрямую, признак обновления ставим вручную
        // Метка времени кадра — без неё фильтры видели бы dt = default_dt_sec
        // на каждом вызове (last_ts инициализирован нулём), и вся временнАя
        // нормировка считалась бы по номиналу, а не по симулируемому времени.
        Arc::make_mut(&mut i_ctx.frame).ts = t0 + Duration::milliseconds((i as f64 * t_step * 1000.0) as i64);
        i_ctx = order_features_filter.eval(i_ctx);
        fft_window = i_ctx.fft_window;
        for feat in &i_ctx.features {
            all_order_ids.push(feat.order_id.clone());
            if feat.order_id == "1x" {
                result.push((i, feat.rms.0));
            }
        }
    }
    log::debug!("Всего срабатываний на '1x': {}", result.len());
    for (frame, rms) in &result {
        log::debug!("  frame={frame}, rms={rms}");
    }
    // ===================== ASSERT 1 — срабатывал ТОЛЬКО нужный ордер =====================
    for order_id in &all_order_ids {
        assert_eq!(
            order_id, "1x",
            "Обнаружено срабатывание постороннего ордера: {order_id}"
        );
    }
    // ===================== ASSERT 2 — сработал не больше N раз =====================
    const MAX_ALLOWED_TRIGGERS: usize = 5;
    assert!(
        result.len() <= MAX_ALLOWED_TRIGGERS,
        "Слишком много срабатываний: {} (допустимо не более {MAX_ALLOWED_TRIGGERS})",
        result.len()
    );
    // ===================== ASSERT 3 — последнее значение соответствует заданному росту тренда =====================
    const SAVING_THRESHOLD: f64 = 0.01;
    let expected_trigger_frame = (
        (1.0 + SAVING_THRESHOLD).ln() / TREND_GROWTH.ln() * total_frames as f64
    ).round() as u64;
    log::debug!(
        "Ожидаемый кадр срабатывания (чистый тренд достиг +{}%): {}",
        SAVING_THRESHOLD * 100.0, expected_trigger_frame
    );
    // Допуск — сколько кадров разницы считаем приемлемым
    let tolerance_frames = total_frames / 20; // ±5% от всего теста
    let (last_frame, _) = *result.last().expect("хотя бы одно срабатывание должно быть");
    assert!(
        (last_frame as i64 - expected_trigger_frame as i64).unsigned_abs() < tolerance_frames,
        "Срабатывание произошло не в момент, когда чистый тренд достиг +{}%: \
        last_frame={last_frame}, expected≈{expected_trigger_frame} (допуск ±{tolerance_frames}). \
        Вероятно, момент спровоцирован помехой, а не честным накоплением тренда.",
        SAVING_THRESHOLD * 100.0
    );
}

/// ## Тест: поведение фильтра не зависит от шага измерений (dt-инвариантность)
///
/// Один и тот же сигнал (линейный дрейф +2% + детерминированный шум) подаётся
/// дважды: с шагом dt_fast = 1.28 с (как на 6000 RPM) и dt_slow = 12.8 с
/// (как на 600 RPM). Если q_time/window_sec заданы в секундах, фильтр должен
/// выдать одинаковый итог в пересчёте на время. Ловит ошибки перевода
/// единиц: если кто-то снова привяжет параметр к числу измерений,
/// траектории разойдутся в 10 раз по скорости реакции.
#[test]
fn order_features_filter_dt_invariance_test() {
    let dbg = Dbg::own("OrderFeaturesFilter-dt-invariance-test");
    // ===================== МАСШТАБ =====================
    const ORDER_RESOLUTION: f64 = 0.01;
    const RPM: f64 = 1650.0;
    const A0: f64 = 200.0;
    const TOTAL_SEC: f64 = 30_000.0; // ~8.3 часа симулируемого времени
    const WINDOW: usize = 10000;     // те же настройки, что в основном тесте
    const Q: f64 = 1e-15;
    const F_SAMPLE: u64 = 320_000;
    let t_step = compute_t_step(ORDER_RESOLUTION, RPM);
    let window_sec = WINDOW as f64 * t_step;
    let q_time = Q / t_step;
    let conf: Conf = serde_yaml::from_str(&format!(
        r#"
        adc:
            sample-rate-hz: {F_SAMPLE}
            chunk-size: 512
            dc-offset: 2047.5
        analysis:
            order-tracking:
                max-order: 100
                order-resolution: {ORDER_RESOLUTION}
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
    "#
    )).unwrap();
    let target_bin_idx = (1.0 * conf.analysis.fft_turns() as f64).round() as usize;
    let num_bins = conf.analysis.n_fft() / 2;
    // Детерминированный LCG-шум (без внешнего rand-крейта): повторяем в обоих прогонах
    let lcg = |i: u64| -> f64 {
        let v = (i.wrapping_mul(2654435761) % 10_000) as f64 / 10_000.0; // 0..1
        v - 0.5 // ±0.5
    };
    // Амплитуда целевого бина как функция времени: дрейф +2% за тест + шум ±0.2%
    let amp_at = |t_sec: f64, i: u64| -> f32 {
        (A0 * (1.0 + 0.02 * t_sec / TOTAL_SEC) + 0.002 * A0 * lcg(i)) as f32
    };
    // Прогон: dt задаётся метками frame.ts, последнее опубликованное rms для "1x"
    let run = |dt: f64| -> (usize, f64) {
        let order_features_filter = OrderFeatureFilter::new(&dbg, conf.analysis.n_fft(), 0.02454, Pass::new());
        let retain = Arc::new(Retain::mock(&dbg, []));
        retain.run().unwrap();
        let mut i_ctx = ImbContext::new_with_params(
            &dbg,
            conf.analysis.samples_per_rev(),
            conf.analysis.n_fft(),
            conf.adc.chunk_size,
            retain.clone(),
            window_sec,
            q_time,
            0.0,   // sigma_min_rel: как было при калибровке теста (без пола)
            0.01,  // saving_threshold: как было при калибровке теста
            0.0,   // history_hold_s = 0.0 — сравнение старого поведения
            t_step,
        );
        let mut fft_window: Vec<Complex<f32>> = Vec::with_capacity(num_bins);
        let n_steps = (TOTAL_SEC / dt) as u64;
        let t0 = Utc::now();
        let mut count = 0usize;
        let mut last_rms = 0.0;
        for i in 0..n_steps {
            let amp = amp_at(i as f64 * dt, i);
            fft_window.clear();
            for b in 0..num_bins {
                fft_window.push(Complex { re: if b == target_bin_idx { amp } else { 0.0 }, im: 0.0 });
            }
            // Буфер переиспользуем через swap вместо копирования ~128 КБ на шаг
            std::mem::swap(&mut i_ctx.fft_window, &mut fft_window);
            i_ctx.fft_updated = true; // тест подменяет fft_window напрямую, признак ставим вручную
            Arc::make_mut(&mut i_ctx.frame).ts = t0 + Duration::milliseconds((i as f64 * dt * 1000.0) as i64);
            i_ctx = order_features_filter.eval(i_ctx);
            for feat in &i_ctx.features {
                if feat.order_id == "1x" {
                    count += 1;
                    last_rms = feat.rms.0;
                }
            }
        }
        (count, last_rms)
    };
    let (count_fast, rms_fast) = run(1.28);  // как 6000 RPM
    let (count_slow, rms_slow) = run(12.8);  // как 600 RPM
    // Число публикаций может отличаться на долю выборки (разная дискретность),
    // но не на порядок: оба фильтра должны видеть один и тот же дрейф
    assert!(
        count_slow as f64 >= count_fast as f64 * 0.5 && count_slow as f64 <= count_fast as f64 * 2.0,
        "число публикаций разошлось: fast={count_fast}, slow={count_slow} — фильтр зависит от dt"
    );
    // Итоговое значение тренда — главная проверка: совпадает в пересчёте на время
    let rel_diff = (rms_fast - rms_slow).abs() / rms_fast.abs().max(1e-12);
    assert!(
        rel_diff < 0.005,
        "итоговые тренды разошлись на {:.2}% (> 0.5%): fast={rms_fast}, slow={rms_slow} — нормировка по времени не работает",
        rel_diff * 100.0
    );
}

/// ## Тест: выдержка публикации в history (history_hold_s, секунды реального времени)
///
/// Ступенька +5% на целевом бине (порог saving_threshold = 1%). При выдержке
/// 1 сутки публикаций быть НЕ должно, пока ступенька не продержалась сутки
/// реального времени (по меткам frame.ts). Ловит: (а) выдержку «по числу
/// измерений» вместо секунд — тогда при другом dt тест дал бы другой результат;
/// (б) случайную публикацию триггера без выдержки.
#[test]
fn order_features_filter_history_hold_test() {
    let dbg = Dbg::own("OrderFeaturesFilter-history-hold-test");
    const ORDER_RESOLUTION: f64 = 0.01;
    const RPM: f64 = 1650.0;
    const A0: f64 = 200.0;
    const F_SAMPLE: u64 = 320_000;
    const WINDOW: usize = 10000;
    const Q: f64 = 1e-15;
    const HOLD_S: f64 = 86_400.0; // 1 сутки выдержки
    const STEP_AFTER_S: f64 = 43_200.0; // ступенька в середине первых суток
    const DT: f64 = 4.65;
    let t_step = compute_t_step(ORDER_RESOLUTION, RPM);
    let conf: Conf = serde_yaml::from_str(&format!(
        r#"
        adc:
            sample-rate-hz: {F_SAMPLE}
            chunk-size: 512
            dc-offset: 2047.5
        analysis:
            order-tracking:
                max-order: 100
                order-resolution: {ORDER_RESOLUTION}
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
    "#
    )).unwrap();
    let target_bin_idx = (1.0 * conf.analysis.fft_turns() as f64).round() as usize;
    let num_bins = conf.analysis.n_fft() / 2;
    // Прогон от 0 до total_s секунд. Ступенька +5% в момент STEP_AFTER_S.
    // Возвращает число публикаций "1x".
    let run = |history_hold_s: f64, total_s: f64| -> usize {
        let order_features_filter = OrderFeatureFilter::new(&dbg, conf.analysis.n_fft(), 0.02454, Pass::new());
        let retain = Arc::new(Retain::mock(&dbg, []));
        retain.run().unwrap();
        let mut i_ctx = ImbContext::new_with_params(
            &dbg,
            conf.analysis.samples_per_rev(),
            conf.analysis.n_fft(),
            conf.adc.chunk_size,
            retain.clone(),
            WINDOW as f64 * t_step,
            Q / t_step,
            0.0,   // sigma_min_rel: как было при калибровке теста (без пола)
            0.01,  // saving_threshold: как было при калибровке теста
            history_hold_s,
            DT,
        );
        let mut fft_window: Vec<Complex<f32>> = Vec::with_capacity(num_bins);
        let n_steps = (total_s / DT) as u64;
        let t0 = Utc::now();
        let mut count = 0usize;
        for i in 0..n_steps {
            let t = i as f64 * DT;
            let amp = if t >= STEP_AFTER_S { A0 * 1.05 } else { A0 };
            fft_window.clear();
            for b in 0..num_bins {
                fft_window.push(Complex { re: if b == target_bin_idx { amp as f32 } else { 0.0 }, im: 0.0 });
            }
            // Буфер переиспользуем через swap вместо копирования ~128 КБ на шаг
            std::mem::swap(&mut i_ctx.fft_window, &mut fft_window);
            i_ctx.fft_updated = true; // тест подменяет fft_window напрямую, признак ставим вручную
            Arc::make_mut(&mut i_ctx.frame).ts = t0 + Duration::milliseconds((t * 1000.0) as i64);
            i_ctx = order_features_filter.eval(i_ctx);
            for feat in &i_ctx.features {
                if feat.order_id == "1x" {
                    count += 1;
                }
            }
        }
        count
    };
    // 1. Ступенька просуществовала 0.9 суток < выдержки 1 сутки → публикаций нет.
    //    (До ступеньки сигнал константен — триггера нет; первичное сохранение
    //    возвращает None по построению.)
    let count_short = run(HOLD_S, STEP_AFTER_S + 0.9 * HOLD_S);
    assert_eq!(
        count_short, 0,
        "публикация появилась раньше выдержки {HOLD_S} с: ступенька просуществовала 0.9 суток"
    );
    // 2. Ступенька просуществовала 1.3 суток > выдержки → ровно одна публикация
    //    (триггер сработал один раз, выдержка сгорела после публикации, baseline обновился).
    let count_long = run(HOLD_S, STEP_AFTER_S + 1.3 * HOLD_S);
    assert_eq!(
        count_long, 1,
        "ожидалась ровно одна публикация после выдержки: ступенька просуществовала 1.3 суток, получено {count_long}"
    );
    // 3. Контроль: выдержка 0.0 — публикация сразу при триггере, без ожидания.
    //    Q увеличен, чтобы фильтр отслеживал ступеньку за десятки шагов: при
    //    микроскопическом Q = 1e-15 адаптивный gate закрывал бы отклик на недели.
    let count_zero = {
        let order_features_filter = OrderFeatureFilter::new(&dbg, conf.analysis.n_fft(), 0.02454, Pass::new());
        let retain = Arc::new(Retain::mock(&dbg, []));
        retain.run().unwrap();
        // Q = 2.5e-7: постоянная времени фильтра ~10³ шагов, ступенька отслеживается
        let mut i_ctx = ImbContext::new_with_params(
            &dbg,
            conf.analysis.samples_per_rev(),
            conf.analysis.n_fft(),
            conf.adc.chunk_size,
            retain.clone(),
            WINDOW as f64 * t_step,
            2.5e-7,
            0.005, // sigma_min_rel — пол измерения как в проде
            0.01,  // saving_threshold
            0.0,   // history_hold_s = 0.0 — публикация сразу при триггере
            DT,
        );
        let mut fft_window: Vec<Complex<f32>> = Vec::with_capacity(num_bins);
        let n_steps = ((STEP_AFTER_S + 8.0 * 3600.0) / DT) as u64; // ступенька + 8 часов
        let t0 = Utc::now();
        let mut count = 0usize;
        for i in 0..n_steps {
            let t = i as f64 * DT;
            let amp = if t >= STEP_AFTER_S { A0 * 1.05 } else { A0 };
            fft_window.clear();
            for b in 0..num_bins {
                fft_window.push(Complex { re: if b == target_bin_idx { amp as f32 } else { 0.0 }, im: 0.0 });
            }
            std::mem::swap(&mut i_ctx.fft_window, &mut fft_window);
            i_ctx.fft_updated = true;
            Arc::make_mut(&mut i_ctx.frame).ts = t0 + Duration::milliseconds((t * 1000.0) as i64);
            i_ctx = order_features_filter.eval(i_ctx);
            for feat in &i_ctx.features {
                if feat.order_id == "1x" {
                    count += 1;
                }
            }
        }
        count
    };
    assert_eq!(
        count_zero, 1,
        "history_hold_s = 0 должен публиковать сразу после триггера (ровно один раз), получено {count_zero}"
    );
}
/// ## Тест: кадры с не обновлённым FFT-окном не доходят до фильтров Калмана
///
/// Реальная схема вызовов конвейера: OrderSpectrum обновляет `fft_window` раз в
/// 128 оборотов вала, а OrderFeatureFilter вызывается на каждом кадре АЦП (1.6 мс).
/// Пока `fft_updated` не выставлен, фильтры обрабатывать не должны: иначе одно
/// и то же измерение учитывалось бы сотни раз, а dt обнулялся бы до 1.6 мс.
/// Ступенька, поданная только на «протухшем» окне, в history не попадает.
#[test]
fn order_features_filter_stale_window_not_processed_test() {
    let dbg = Dbg::own("OrderFeaturesFilter-stale-window-test");
    const ORDER_RESOLUTION: f64 = 0.01;
    const RPM: f64 = 1650.0;
    const A0: f64 = 200.0;
    const F_SAMPLE: u64 = 320_000;
    const WINDOW: usize = 10000;
    const DT: f64 = 4.65;
    let t_step = compute_t_step(ORDER_RESOLUTION, RPM);
    let conf: Conf = serde_yaml::from_str(&format!(
        r#"
        adc:
            sample-rate-hz: {F_SAMPLE}
            chunk-size: 512
            dc-offset: 2047.5
        analysis:
            order-tracking:
                max-order: 100
                order-resolution: {ORDER_RESOLUTION}
            bands:
                low-order: 0.5..5.0
                mid-hz: ..5000
                high-hz: 5000..10000
    "#
    )).unwrap();
    let target_bin_idx = (1.0 * conf.analysis.fft_turns() as f64).round() as usize;
    let num_bins = conf.analysis.n_fft() / 2;
    let order_features_filter = OrderFeatureFilter::new(&dbg, conf.analysis.n_fft(), 0.02454, Pass::new());
    let retain = Arc::new(Retain::mock(&dbg, []));
    retain.run().unwrap();
    // history_hold_s = 0.0 — любое видимое фильтрами изменение публикуется сразу.
    // q_time = 2.5e-7 и пол σ_min = 0.5%: фильтр отслеживает ступеньку за один
    // шаг (иначе, при микроскопическом q, адаптивный gate держал бы ворота
    // закрытыми, и ступенька не опубликовалась бы за разумное время теста).
    let mut i_ctx = ImbContext::new_with_params(
        &dbg,
        conf.analysis.samples_per_rev(),
        conf.analysis.n_fft(),
        conf.adc.chunk_size,
        retain.clone(),
        WINDOW as f64 * t_step,
        2.5e-7,
        0.005, // sigma_min_rel — пол измерения как в проде
        0.01,  // saving_threshold
        0.0,   // history_hold_s = 0.0
        DT,
    );
    let mut fft_window: Vec<Complex<f32>> = Vec::with_capacity(num_bins);
    let t0 = Utc::now();
    let mut total_features = 0usize;
    let mut step = |i_ctx: ImbContext, fft_window: &mut Vec<Complex<f32>>, amp: f64, ts_offset_s: f64, fft_updated: bool| -> (ImbContext, usize) {
        fft_window.clear();
        for b in 0..num_bins {
            fft_window.push(Complex { re: if b == target_bin_idx { amp as f32 } else { 0.0 }, im: 0.0 });
        }
        let mut i_ctx = i_ctx;
        std::mem::swap(&mut i_ctx.fft_window, fft_window);
        i_ctx.fft_updated = fft_updated;
        Arc::make_mut(&mut i_ctx.frame).ts = t0 + Duration::milliseconds((ts_offset_s * 1000.0) as i64);
        let i_ctx = order_features_filter.eval(i_ctx);
        let count = i_ctx.features.len();
        (i_ctx, count)
    };
    // 1. Окно с амплитудой 100 и признаком обновления — первичная инициализация фильтров
    let (ctx, n) = step(i_ctx, &mut fft_window, A0, 0.0, true);
    i_ctx = ctx;
    total_features += n;
    assert_eq!(total_features, 0, "первый вызов не должен ничего публиковать");
    // 2. Амплитуда изменилась на диске теста, но окно НЕ обновилось — фильтры не трогаем
    let (ctx, n) = step(i_ctx, &mut fft_window, A0 * 1.05, DT, false);
    i_ctx = ctx;
    total_features += n;
    assert_eq!(total_features, 0, "ступенька на протухшем окне попала в history");
    // 3. Возврат к 100 с честным признаком обновления — фильтры по-прежнему видят 100
    let (ctx, n) = step(i_ctx, &mut fft_window, A0, 2.0 * DT, true);
    i_ctx = ctx;
    total_features += n;
    assert_eq!(total_features, 0, "фильтры обработали данные, которых не было в fft_window");
    // 4. Контроль: честная ступенька +105% с обновлением — ровно одна публикация
    let (_, n) = step(i_ctx, &mut fft_window, A0 * 1.05, 3.0 * DT, true);
    total_features += n;
    assert_eq!(total_features, 1, "честная ступенька не опубликовалась ровно один раз");
}
