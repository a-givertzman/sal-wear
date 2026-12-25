use chrono::Utc;
use sal_core::dbg::Dbg;
use crate::{Eval, ImbContext, Phase};

/// ### Фильтрует целевые кратности частот вращения (0.5x..3x RPM).
///
/// Выявление устойчивого изменения гармоник углового домена
///
/// [Подробнее о выявлении дефектов](../../../design/order-feature-filter.md)
pub struct OrderFeatureFilter<Child> {
    /// Сдвиг угла между началом и концом выборок FFT в радианах.
    phase_offset: f64,
    /// Предыдущий узел конвейера вычислений (например, спектральный анализ).
    child: Child,
    dbg: Dbg,
}
impl<Child> OrderFeatureFilter<Child>
where
    Child: Eval<ImbContext, ImbContext> + Send + 'static {
    ///
    /// ### Returns `OrderFeatureFilter` new instance
    /// - `parent` - Идентификатор родительской сущности (для отладки).
    /// - `n_fft` - Размер FFT выборки спектрального анализа в угловой области.
    /// - `angular_step_rad` - Шаг угловой сетки в радианах.
    /// - `child` - Дочерний (предыдущий) расчетный шаг
    pub fn new(parent: impl AsRef<str>, n_fft: usize, angular_step_rad: f64, child: Child) -> Self {
        let dbg = Dbg::new(parent, crate::me::<Self>());
        Self {
            phase_offset: (n_fft as f64 - 1.0) * angular_step_rad,
            child,
            dbg,
        }
    }
    /// ### Вычисляем точный угол фазы начала БПФ-окна.
    #[inline]
    fn start_phase(&self, last_phase: Phase<f64>) -> f64 {
        last_phase.to_radians() - self.phase_offset
    }
}
impl<Child> Eval<ImbContext, ImbContext> for OrderFeatureFilter<Child>
where
    Child: Eval<ImbContext, ImbContext> + Send + 'static {
    //
    #[inline]
    fn eval(&self, ctx: ImbContext) -> ImbContext {
        let mut ctx = self.child.eval(ctx);
        ctx.features.clear();
        if ctx.is_err() {
            return ctx.pass_err(&self.dbg, "eval");
        }
        if !ctx.fft_updated {
            // FFT-окно не обновилось с прошлого прохода (кадры АЦП идут каждые
            // 1.6 мс, а окно закрывается раз в 128 оборотов) — обрабатывать нечего.
            // Повторная обработка того же спектра искажала бы dt-нормировку
            // (dt ≈ 1.6 мс вместо 1.28…12.8 с) и многократно учитывала бы
            // одно и то же измерение.
            return ctx;
        }
        ctx.fft_updated = false;
        let start_phase = self.start_phase(ctx.total_phase);
        // Метка времени АЦП-кадра, unix-секунды, дробные. FFT-окно закрывается
        // по оборотам вала, поэтому реальный шаг между вызовами filter.eval
        // плавает (1.28…12.8 с): dt, окна ShortSigma и выдержка history
        // считаются по этой метке, а не по номиналу и не по Utc::now().
        let now_ts = ctx.frame.ts.timestamp_millis() as f64 / 1000.0;
        for filter in ctx.filters.iter() {
            if let Some(rms) = filter.eval(&ctx.fft_window, now_ts) {
                let ix = filter.order_index();
                let fft_val = ctx.fft_window[ix];
                let local_phase = f64::atan2(fft_val.im as f64, fft_val.re as f64);
                let order = filter.target_order();
                let phase = Phase(local_phase - (order.value() * start_phase)).normalize_signed();
                ctx.features.push(super::DiagFeatures::new(
                    Utc::now(),
                    filter.target_order(),
                    filter.order_id().to_string(),
                    rms,
                    phase,
                    ctx.rpm,
                ));
            }
        }
        ctx
    }
    //
    fn exit(&self) {
        self.child.exit();
    }
}
