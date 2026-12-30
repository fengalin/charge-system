//! Hand-rolled canvas line plotter (replaces Chart.js).
//!
//! One chart per enabled metric key. A key whose samples exist from both
//! sources (power, voltage) draws **two series on the same chart** — the CP
//! (`MeterValues`) and the mains (`DpmData`) — on a shared time and y
//! axis, with a click-to-hide legend. The scrub tooltip snaps to the nearest
//! *timestamp* (vertical crosshair) and lists every visible series' value at
//! that instant (a series with no sample within the snap radius gets no
//! row), so a tap never has to guess which series was meant. The popup
//! survives data redraws: it re-snaps and updates instead of being wiped.
//!
//! Linear epoch-ms x axis, per-series bucketed downsample targeting 700 points
//! (each source is downsampled separately — bucketing the mixed buffer would
//! average CP and mains values into fiction). Raw per-source cadence gaps are
//! detected within retained `Available` status regimes, then preserved through
//! downsampling, lines and area fills. Small dots mark both ends of intervals
//! larger than one tenth of the selected window and samples isolated on both
//! sides so sparse data never renders blank. Fixed per-series colors, y scale
//! following the plotted period's data range (headroom on both ends — no zero
//! pinning, no fixed ceiling) with nice 1/2/5 tick steps and matching label
//! precision. Redraws are event-driven (SSE sample, tab switch, window resize —
//! there is no periodic tick). Canvas backing stores are scaled by
//! `devicePixelRatio` for crisp lines.
//!
//! A shared drag-to-zoom gesture covers every plot above the time-axis scrub
//! strip and reuses a frozen metric and status snapshot while SSE updates
//! continue in the background. Horizontal drags in the strip move the tooltip
//! instead. Reset restores the live view without a request. Drags starting
//! outside plots retain horizontal tab swipes.

use std::cell::RefCell;
use std::collections::HashMap;

use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, HtmlElement, MouseEvent, PointerEvent};

use charge_system_common_model::{ChargeStatus, MetricSource, Metrics};
use charge_system_web_model::EventLogEntry;

use super::dom;
use super::state;

/// Downsample target per source, with gap preservation taking precedence.
const MAX_POINTS: usize = 700;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// Windows wider than this show weekday info on the x axis (the short
/// weekday at local 0:00) instead of `HH:MM` everywhere.
const DAY_MS: i64 = 24 * HOUR_MS;
/// Pointer within this many css px of a sample's x snaps the crosshair to it.
const SNAP_PX: f64 = 18.0;
/// Touch-down within this many CSS px of the pinned crosshair keeps its tooltip.
const TOUCH_PIN_SLOP_PX: f64 = 16.0;
const X_TICK_TARGET: i64 = 5;
const X_TICK_STEPS_MS: &[i64] = &[
    MINUTE_MS,
    2 * MINUTE_MS,
    5 * MINUTE_MS,
    10 * MINUTE_MS,
    15 * MINUTE_MS,
    30 * MINUTE_MS,
    HOUR_MS,
    2 * HOUR_MS,
    6 * HOUR_MS,
    12 * HOUR_MS,
    DAY_MS,
    2 * DAY_MS,
    7 * DAY_MS,
];
/// Minimum cadence-gap threshold (ms).
///
/// The effective threshold also uses trailing intervals within the current status regime.
const SPAN_GAP_MS: i64 = 3 * 60_000;
const CADENCE_TRAIL_INTERVALS: usize = 3;
const DOT_GAP_WINDOW_DIVISOR: i64 = 10;
const DOT_RADIUS: f64 = 2.0;
const ZOOM_MIN_SPAN_PX: f64 = 16.0;
const ZOOM_DOMINANCE: f64 = 1.5;
/// Height above the time axis that belongs to the tooltip scrub strip.
const SCRUB_AXIS_MARGIN_PX: f64 = 16.0;
/// Fractional y headroom added on both ends of the data range.
const Y_HEADROOM: f64 = 0.08;

/// Canvas insets (css px): room for y tick labels / x tick labels.
const PAD_L: f64 = 34.0;
const PAD_R: f64 = 10.0;
const PAD_T: f64 = 10.0;
const PAD_B: f64 = 22.0;
/// Minimum canvas size (css px) kept when the box collapses.
const MIN_CSS_W: f64 = 10.0;
const MIN_CSS_H: f64 = 10.0;
/// Minimum box size (css px) before the canvas is resized at all.
const MIN_BOX_PX: f64 = 16.0;
/// Box padding (css px) subtracted from the box size to get the canvas size.
const BOX_PAD_PX: f64 = 16.0;

/// How a metric's values are aggregated inside a downsample bucket.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    /// Mean of the bucket (power, voltage, temperature).
    Average,
    /// Last value of the bucket (cumulative counters: energy).
    Last,
}

/// One plottable series of a metric chart: which source it reads, and its
/// display identity (legend label + line color).
#[derive(Clone, Copy)]
pub struct SeriesDef {
    pub source: MetricSource,
    pub label: &'static str,
    pub color: &'static str,
}

/// Metric definition (one chart, one toggle). `integer` marks metrics whose
/// values are whole numbers in practice (voltage, temperature): their y
/// ticks and tooltips show no decimal places.
#[derive(Clone, Copy)]
pub struct MetricDef {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub integer: bool,
    pub aggregate: Aggregate,
    /// The series drawn on this chart, in legend and draw order. Keys with
    /// samples from both sources (power, voltage) list **mains first, CP
    /// last**: the CP line is drawn on top, so the series the user cares
    /// about is never covered (mains power/voltage always run >= the
    /// CP's — the mains counter feeds the CP — so the two run close).
    pub series: &'static [SeriesDef],
}

impl MetricDef {
    /// Tooltip value format: whole numbers for `integer` metrics, 3 decimals
    /// otherwise.
    pub fn fmt_value(&self, v: f64) -> String {
        if self.integer {
            format!("{v:.0}")
        } else {
            format!("{v:.3}")
        }
    }
}

pub const METRICS: &[MetricDef] = &[
    MetricDef {
        key: "power",
        label: "Power",
        unit: "kW",
        integer: false,
        aggregate: Aggregate::Average,
        series: &[
            SeriesDef {
                source: MetricSource::DpmData,
                label: "Mains",
                color: "#5aa9e6",
            },
            SeriesDef {
                source: MetricSource::MeterValues,
                label: "CP",
                color: "#f2994a",
            },
        ],
    },
    MetricDef {
        key: "temp",
        label: "Temperature",
        unit: "\u{00b0}C",
        integer: true,
        aggregate: Aggregate::Average,
        series: &[SeriesDef {
            source: MetricSource::MeterValues,
            label: "CP",
            color: "#e0705a",
        }],
    },
    MetricDef {
        key: "voltage",
        label: "Voltage",
        unit: "V",
        integer: true,
        aggregate: Aggregate::Average,
        series: &[
            SeriesDef {
                source: MetricSource::DpmData,
                label: "Mains",
                color: "#c58af0",
            },
            SeriesDef {
                source: MetricSource::MeterValues,
                label: "CP",
                color: "#e6b45a",
            },
        ],
    },
    MetricDef {
        key: "energy",
        label: "Energy",
        unit: "kWh",
        integer: false,
        aggregate: Aggregate::Last,
        series: &[SeriesDef {
            source: MetricSource::MeterValues,
            label: "CP",
            color: "#e99b8c",
        }],
    },
];

// The charts, by `MetricDef::key`. WASM is single-threaded, so a
// `thread_local` needs no `unsafe Sync` wrapper; access it only through the
// scoped `with_charts` / `with_charts_ref` helpers (a nested `borrow_mut`
// would panic and wedge the `RefCell`).

/// Downsampled `(ts, value)` points of every series, keyed by
/// (metric key, source).
type SeriesMap = HashMap<(String, MetricSource), Vec<(i64, f64)>>;
type GapMap = HashMap<(String, MetricSource), Vec<bool>>;
type RenderedSeries<'a> = (&'a SeriesDef, &'a [(i64, f64)], &'a [bool]);

#[derive(Clone, Copy)]
struct ChartScale {
    xmin: i64,
    xmax: i64,
    plot_l: f64,
    plot_r: f64,
    plot_t: f64,
    plot_b: f64,
    overlay_x: f64,
    overlay_y: f64,
}

#[derive(Clone, Copy)]
struct Press {
    id: i32,
    x: f64,
    y: f64,
    scale: ChartScale,
}

impl Press {
    /// Returns whether the movement from this press starts a zoom selection.
    ///
    /// The time axis and the scrub margin above it always move the tooltip instead.
    fn is_zoom_drag(&self, x: f64, y: f64) -> bool {
        let dx = x - self.x;
        let dy = y - self.y;
        self.y < self.scale.plot_b - SCRUB_AXIS_MARGIN_PX
            && dx.abs() >= ZOOM_MIN_SPAN_PX
            && dx.abs() > dy.abs() * ZOOM_DOMINANCE
    }
}

/// Metric samples and the status history needed to interpret their cadence.
#[derive(Clone, Default)]
struct SampleSnapshot {
    metrics: Vec<Metrics>,
    events: Vec<EventLogEntry>,
}

impl SampleSnapshot {
    fn current() -> Self {
        state::with_state(|s| Self {
            metrics: s.metrics.clone(),
            events: s.events.clone(),
        })
    }
}

/// Cadence regimes derived from transitions into or out of `Available`.
struct StatusRegimes {
    starts: Vec<(i64, u64)>,
}

impl StatusRegimes {
    /// Builds regimes from newest-first retained status events.
    ///
    /// Reversing before the stable timestamp sort preserves arrival order for
    /// equal timestamps.
    fn new(events: &[EventLogEntry]) -> Self {
        let mut events: Vec<&EventLogEntry> = events.iter().rev().collect();
        events.sort_by_key(|event| event.ts.0);
        let mut starts = Vec::new();
        let mut previous = None;
        for event in events {
            if previous.is_some_and(|status: ChargeStatus| {
                (status == ChargeStatus::Available) != (event.status == ChargeStatus::Available)
            }) {
                let regime = starts.len() as u64 + 1;
                starts.push((event.ts.0, regime));
            }
            previous = Some(event.status);
        }
        Self { starts }
    }

    /// Returns the regime at `ts`, or zero before the first recorded boundary.
    fn at(&self, ts: i64) -> u64 {
        let index = self.starts.partition_point(|(start, _)| *start <= ts);
        if index == 0 {
            0
        } else {
            self.starts[index - 1].1
        }
    }

    /// Marks intervals that start a new span.
    ///
    /// The first interval in a regime establishes its cadence baseline.
    fn gap_flags(&self, points: &[(i64, f64)]) -> Vec<bool> {
        let mut gaps = vec![false; points.len()];
        let mut trail = Vec::with_capacity(CADENCE_TRAIL_INTERVALS);
        for i in 1..points.len() {
            let regime = self.at(points[i].0);
            if regime != self.at(points[i - 1].0) {
                gaps[i] = true;
                trail.clear();
                continue;
            }
            let interval = points[i].0 - points[i - 1].0;
            if let Some(threshold) = Self::trailing_threshold(&trail) {
                gaps[i] = interval > threshold;
            }
            trail.push(interval);
            if trail.len() > CADENCE_TRAIL_INTERVALS {
                trail.remove(0);
            }
        }
        gaps
    }

    /// Returns the cadence threshold for a non-empty trailing history.
    fn trailing_threshold(intervals: &[i64]) -> Option<i64> {
        if intervals.is_empty() {
            return None;
        }
        let mut sorted = intervals.to_vec();
        sorted.sort_unstable();
        let median = sorted[(sorted.len() - 1) / 2];
        Some(SPAN_GAP_MS.max(3 * median))
    }
}

struct Selection {
    pointer_id: i32,
    chart_key: String,
    start_x: f64,
    current_x: f64,
    scale: ChartScale,
    snapshot: SampleSnapshot,
}

impl Selection {
    fn new(chart_key: String, press: Press, current_x: f64, snapshot: SampleSnapshot) -> Self {
        let start_x = press.x.clamp(press.scale.plot_l, press.scale.plot_r);
        let current_x = current_x.clamp(press.scale.plot_l, press.scale.plot_r);
        Self {
            pointer_id: press.id,
            chart_key,
            start_x,
            current_x,
            scale: press.scale,
            snapshot,
        }
    }

    fn set_position(&mut self, x: f64) {
        self.current_x = x.clamp(self.scale.plot_l, self.scale.plot_r);
    }

    /// Returns the selected timestamp range.
    ///
    /// Returns `None` for a drag narrower than `ZOOM_MIN_SPAN_PX`, a degenerate
    /// scale, or an empty range.
    fn range(&self) -> Option<(i64, i64)> {
        let left = self.start_x.min(self.current_x);
        let right = self.start_x.max(self.current_x);
        let degenerate =
            self.scale.plot_r <= self.scale.plot_l || self.scale.xmax <= self.scale.xmin;
        if right - left < ZOOM_MIN_SPAN_PX || degenerate {
            return None;
        }
        let from = t_of_x(
            self.scale.plot_l,
            self.scale.plot_r,
            self.scale.xmin,
            self.scale.xmax,
            left,
        );
        let to = t_of_x(
            self.scale.plot_l,
            self.scale.plot_r,
            self.scale.xmin,
            self.scale.xmax,
            right,
        );
        (to > from).then_some((from, to))
    }

    fn overlay(&self) -> (f64, f64) {
        let left = self.start_x.min(self.current_x);
        let right = self.start_x.max(self.current_x);
        (left, right - left)
    }

    fn render_base(&self) {
        render_range(&self.snapshot, (self.scale.xmin, self.scale.xmax), false);
    }
}

struct Zoom {
    range: (i64, i64),
    snapshot: SampleSnapshot,
}

impl Zoom {
    /// Creates a frozen view for `range`.
    fn new(range: (i64, i64), snapshot: SampleSnapshot) -> Self {
        Self { range, snapshot }
    }

    fn render(&self, resize: bool) {
        render_range(&self.snapshot, self.range, resize);
    }
}

#[derive(Default)]
struct ZoomState {
    active: Option<Zoom>,
    selection: Option<Selection>,
}

thread_local! {
    static CHARTS: RefCell<HashMap<String, Chart>> = RefCell::new(HashMap::new());
    /// The last per-series downsampled points + window computed by
    /// `sync`/`redraw_all`, reused by the pointer scrub (which runs per
    /// `pointermove` and must not re-extract + re-downsample the samples
    /// every time). Keyed by (metric key, source).
    static LAST_DS: RefCell<Option<(SeriesMap, i64)>> = const { RefCell::new(None) };
    /// The completed zoom and any pending span selection.
    static ZOOM: RefCell<ZoomState> = const {
        RefCell::new(ZoomState {
            active: None,
            selection: None,
        })
    };
}

fn with_charts<R>(f: impl FnOnce(&mut HashMap<String, Chart>) -> R) -> R {
    CHARTS.with(|c| f(&mut c.borrow_mut()))
}

fn with_charts_ref<R>(f: impl FnOnce(&HashMap<String, Chart>) -> R) -> R {
    CHARTS.with(|c| f(&c.borrow()))
}

fn with_zoom<R>(f: impl FnOnce(&mut ZoomState) -> R) -> R {
    ZOOM.with(|zoom| f(&mut zoom.borrow_mut()))
}

fn with_active_zoom_ref<R>(f: impl FnOnce(&Zoom) -> R) -> Option<R> {
    ZOOM.with(|zoom| zoom.borrow().active.as_ref().map(f))
}

fn with_selection_ref<R>(f: impl FnOnce(&Selection) -> R) -> Option<R> {
    ZOOM.with(|zoom| zoom.borrow().selection.as_ref().map(f))
}

fn zoom_active() -> bool {
    ZOOM.with(|zoom| {
        let zoom = zoom.borrow();
        zoom.active.is_some() || zoom.selection.is_some()
    })
}

fn has_active_zoom() -> bool {
    ZOOM.with(|zoom| zoom.borrow().active.is_some())
}

fn selection_active() -> bool {
    ZOOM.with(|zoom| zoom.borrow().selection.is_some())
}

/// Publish the downsampled series the charts were last drawn from.
fn set_last_ds(ds: SeriesMap, window: i64) {
    LAST_DS.with(|c| *c.borrow_mut() = Some((ds, window)));
}

struct Chart {
    canvas: HtmlCanvasElement,
    dpr: f64,
    css_w: f64,
    css_h: f64,
    /// Canvas origin within the positioned chart box's padding box. The
    /// absolutely positioned tooltip/crosshair use that coordinate space,
    /// while their plotting coordinates are canvas-relative.
    overlay_x: f64,
    overlay_y: f64,
    /// X scale of the last draw (plot-area left/right edges in css px).
    xmin: i64,
    xmax: i64,
    plot_l: f64,
    plot_r: f64,
    /// Y scale of the last draw, in css px (for the crosshair span).
    plot_t: f64,
    plot_b: f64,
    ymin: f64,
    ymax: f64,
    /// Scrub popup + crosshair: shown while a pointer is on the chart
    /// (hover or press).
    tip: HtmlElement,
    xhair: HtmlElement,
    /// X (css px, canvas-relative) of the crosshair the tooltip is pinned
    /// to (`-1` when the tooltip is not up). Used to detect a touch starting
    /// on the pinned crosshair so pointer-down does not move it.
    tip_px: f64,
    /// Series the user hid through the legend (neither drawn nor in the tip).
    hidden_series: Vec<MetricSource>,
    /// Pointer press that started on this canvas, including its original scale.
    press: Option<Press>,
    zoom_overlay: HtmlElement,
}

/// The pointer event kinds the chart canvas listens to (replaces the old
/// magic `0..=4u8` dispatch).
#[derive(Clone, Copy)]
enum PointerKind {
    Down,
    Move,
    Up,
    Cancel,
    Leave,
}

impl Chart {
    /// Creates a chart's DOM and sizes its canvas.
    ///
    /// The legend shares the title row to keep charts compact on phones.
    fn new(m: &MetricDef) -> Self {
        let host = dom::el_html("charts");
        let wrap = dom::create("div");
        dom::add_class(&wrap, "chart-wrap");
        wrap.set_id(&format!("chart-{}", m.key));
        let header = dom::create("div");
        dom::add_class(&header, "chart-header");
        let h = dom::create("h3");
        dom::set_text(&h, &format!("{} ({})", m.label, m.unit));
        header.append_child(&h).expect("append title");

        let legend = dom::create("div");
        dom::add_class(&legend, "chart-legend");
        for ser in m.series {
            let item = dom::create("span");
            dom::add_class(&item, "chart-legend-item");
            let dot = dom::create("span");
            dom::add_class(&dot, "dot");
            dom::set_style(&dot, "background", ser.color);
            let label = dom::create("span");
            dom::set_text(&label, ser.label);
            item.append_child(&dot).expect("append dot");
            item.append_child(&label).expect("append label");

            if m.series.len() > 1 {
                dom::add_class(&item, "clickable");
                dom::add_listener(&item, "click", {
                    let item2 = item.clone();
                    let key = m.key.to_string();
                    let source = ser.source;
                    move |_e| {
                        with_charts(|charts| {
                            if let Some(chart) = charts.get_mut(&key) {
                                if chart.hidden_series.contains(&source) {
                                    chart.hidden_series.retain(|s| *s != source);
                                    dom::remove_class(&item2, "off");
                                } else {
                                    chart.hidden_series.push(source);
                                    dom::add_class(&item2, "off");
                                }
                            }
                        });
                        refresh_visibility();
                    }
                });
            }
            legend.append_child(&item).expect("append legend item");
        }

        let chart_box = dom::create("div");
        dom::add_class(&chart_box, "chart-box");
        let canvas: HtmlCanvasElement = dom::create("canvas").dyn_into().expect("canvas");
        // The pointer-scrub handlers derive the metric key from the canvas id
        // (`chart-<key>`), so the canvas itself must carry it (not just the
        // wrapper).
        canvas.set_id(&format!("chart-{}", m.key));
        let zoom_overlay: HtmlElement = dom::create("div").dyn_into().expect("zoom overlay div");
        dom::add_class(&zoom_overlay, "chart-zoom-selection");
        dom::add_class(&zoom_overlay, "hidden");
        let xhair: HtmlElement = dom::create("div").dyn_into().expect("xhair div");
        dom::add_class(&xhair, "chart-xhair");
        dom::add_class(&xhair, "hidden");
        let tip: HtmlElement = dom::create("div").dyn_into().expect("tip div");
        dom::add_class(&tip, "chart-tip");
        dom::add_class(&tip, "hidden");
        chart_box.append_child(&canvas).expect("append canvas");
        chart_box
            .append_child(&zoom_overlay)
            .expect("append zoom overlay");
        chart_box.append_child(&xhair).expect("append xhair");
        chart_box.append_child(&tip).expect("append tip");
        header.append_child(&legend).expect("append legend");
        wrap.append_child(&header).expect("append header");
        wrap.append_child(&chart_box).expect("append box");
        host.append_child(&wrap).expect("append wrap");

        let dpr = dom::window().device_pixel_ratio().max(1.0);
        let mut chart = Chart {
            canvas: canvas.clone(),
            dpr,
            css_w: 0.0,
            css_h: 0.0,
            overlay_x: 0.0,
            overlay_y: 0.0,
            xmin: 0,
            xmax: 0,
            plot_l: 0.0,
            plot_r: 0.0,
            plot_t: 0.0,
            plot_b: 0.0,
            ymin: 0.0,
            ymax: 0.0,
            tip,
            xhair,
            zoom_overlay,
            tip_px: -1.0,
            hidden_series: Vec::new(),
            press: None,
        };
        chart.resize();
        chart.attach_pointer_events();
        chart
    }

    fn resize(&mut self) {
        // The canvas fills `.chart-box` (display block, 8px padding each side).
        let chart_box = match self.canvas.parent_element() {
            Some(b) => b,
            None => return,
        };
        let r = chart_box.get_bounding_client_rect();
        // `offsetLeft/Top` are relative to the positioned chart box and
        // exclude its border, matching the absolute overlays' containing
        // block (the padding box). Bounding-rect subtraction would include
        // the border and shift the overlays by that extra pixel.
        self.overlay_x = self.canvas.offset_left() as f64;
        self.overlay_y = self.canvas.offset_top() as f64;
        if r.width() > 0.0 {
            self.css_w = (r.width().max(MIN_BOX_PX) - BOX_PAD_PX).max(MIN_CSS_W);
            self.css_h = (r.height().max(MIN_BOX_PX) - BOX_PAD_PX).max(MIN_CSS_H);
            self.size_canvas();
        }
    }

    fn size_canvas(&self) {
        let c = &self.canvas;
        c.set_width((self.css_w * self.dpr).round() as u32);
        c.set_height((self.css_h * self.dpr).round() as u32);
        dom::set_style(c, "width", &format!("{:.0}px", self.css_w));
        dom::set_style(c, "height", &format!("{:.0}px", self.css_h));
    }

    fn scale(&self) -> ChartScale {
        ChartScale {
            xmin: self.xmin,
            xmax: self.xmax,
            plot_l: self.plot_l,
            plot_r: self.plot_r,
            plot_t: self.plot_t,
            plot_b: self.plot_b,
            overlay_x: self.overlay_x,
            overlay_y: self.overlay_y,
        }
    }

    fn ctx(&self) -> Option<CanvasRenderingContext2d> {
        // A missing 2D context is `None` — do not cast an empty JS value into
        // a context (every draw call would then throw in JS).
        self.canvas
            .get_context("2d")
            .ok()?
            .and_then(|o| o.dyn_into::<CanvasRenderingContext2d>().ok())
    }

    /// Handles pointer scrubbing and drag-to-zoom on the chart.
    ///
    /// Quick taps scrub and pin touch tooltips. Horizontal drags above the
    /// time-axis scrub strip select a shared zoom span. Drags in the strip move
    /// the tooltip instead. Vertical page scrolling stays native
    /// (`touch-action: pan-y`).
    fn attach_pointer_events(&mut self) {
        // `setPointerCapture`/`releasePointerCapture` are plain methods on
        // `EventTarget` (the capture target is `this`), so call them directly.
        // Fetching them off the *event* first is what a DOM spec trap is: the
        // spec says calling `setPointerCapture` on a different element while
        // the event is dispatching must throw, which made the old
        // `Reflect.apply` path abort the whole wasm instance.
        for (ev, kind) in [
            ("pointerdown", PointerKind::Down),
            ("pointermove", PointerKind::Move),
            ("pointerup", PointerKind::Up),
            ("pointercancel", PointerKind::Cancel),
            ("pointerleave", PointerKind::Leave),
        ] {
            let c = self.canvas.clone();
            let c2 = c.clone();
            let c3 = c.clone();
            dom::add_listener(&c, ev, move |e: &web_sys::Event| {
                let p = e.unchecked_ref::<PointerEvent>();
                let key = c2
                    .id()
                    .strip_prefix("chart-")
                    .unwrap_or_default()
                    .to_string();
                let is_touch = p.pointer_type() == "touch";
                match kind {
                    PointerKind::Down => {
                        let me = e.unchecked_ref::<web_sys::MouseEvent>();
                        let rect = c2.get_bounding_client_rect();
                        let x = me.client_x() as f64 - rect.left();
                        let y = me.client_y() as f64 - rect.top();
                        let (accepted, scrub) = with_charts(|charts| {
                            let Some(chart) = charts.get_mut(&key) else {
                                return (false, false);
                            };
                            if chart.press.is_some() {
                                return (false, false);
                            }
                            let scale = chart.scale();
                            chart.press = Some(Press {
                                id: p.pointer_id(),
                                x,
                                y,
                                scale,
                            });
                            let pinned = is_touch
                                && !chart.tip.class_list().contains("hidden")
                                && (chart.tip_px - x).abs() <= TOUCH_PIN_SLOP_PX;
                            (true, !pinned)
                        });
                        if !accepted {
                            return;
                        }
                        let _ = c3.set_pointer_capture(p.pointer_id());
                        if scrub {
                            Chart::scrub(&c2, e);
                        }
                    }
                    PointerKind::Move => Chart::move_pointer(&c2, e),
                    PointerKind::Up => {
                        finish_selection(p.pointer_id(), true);
                        let claimed = with_charts(|charts| {
                            if let Some(chart) = charts.get_mut(&key)
                                && chart.press.is_some_and(|press| press.id == p.pointer_id())
                            {
                                chart.press = None;
                                true
                            } else {
                                false
                            }
                        });
                        if is_touch {
                            // Touch release preserves the tooltip's pinned or hidden state.
                            if claimed {
                                let _ = c3.release_pointer_capture(p.pointer_id());
                            }
                        } else {
                            // Mouse: click/press ends the tooltip (unchanged).
                            let _ = c3.release_pointer_capture(p.pointer_id());
                            Chart::hide_tip(&key);
                        }
                    }
                    PointerKind::Leave => {
                        // The mouse left the canvas (e.g. a press-drag that
                        // ended off-chart): hide the tooltip as a mouse
                        // release would.
                        if !is_touch {
                            Chart::hide_tip(&key);
                        }
                    }
                    PointerKind::Cancel => {
                        // The browser took the gesture, e.g. for vertical scrolling.
                        finish_selection(p.pointer_id(), false);
                        with_charts(|charts| {
                            if let Some(chart) = charts.get_mut(&key)
                                && chart.press.is_some_and(|press| press.id == p.pointer_id())
                            {
                                chart.press = None;
                            }
                        });
                        Chart::hide_tip(&key);
                    }
                }
            });
        }
    }

    fn move_pointer(canvas: &HtmlCanvasElement, e: &web_sys::Event) {
        let p = e.unchecked_ref::<PointerEvent>();
        let m = e.unchecked_ref::<MouseEvent>();
        let key = canvas
            .id()
            .strip_prefix("chart-")
            .unwrap_or_default()
            .to_string();
        let rect = canvas.get_bounding_client_rect();
        let x = m.client_x() as f64 - rect.left();
        let y = m.client_y() as f64 - rect.top();
        let press = with_charts_ref(|charts| charts.get(&key).and_then(|chart| chart.press));
        let Some(press) = press.filter(|press| press.id == p.pointer_id()) else {
            Chart::scrub(canvas, e);
            return;
        };
        let selecting = with_zoom(|zoom| {
            if let Some(selection) = zoom.selection.as_mut()
                && selection.pointer_id == p.pointer_id()
                && selection.chart_key == key
            {
                selection.set_position(x);
                true
            } else {
                false
            }
        });
        if selecting {
            e.prevent_default();
            refresh_selection_overlay(&key);
            return;
        }
        if press.is_zoom_drag(x, y) {
            e.prevent_default();
            begin_selection(&key, press, x);
            return;
        }
        Chart::scrub(canvas, e);
    }

    /// Shows the scrub tooltip for a canvas pointer position.
    fn scrub(canvas: &HtmlCanvasElement, e: &web_sys::Event) {
        let p = e.unchecked_ref::<PointerEvent>();
        let ptype = p.pointer_type();
        let m = e.unchecked_ref::<MouseEvent>();
        let key = canvas
            .id()
            .strip_prefix("chart-")
            .unwrap_or_default()
            .to_string();
        let rect = canvas.get_bounding_client_rect();
        let x = m.client_x() as f64 - rect.left();
        Chart::show_tip(&key, x, ptype != "mouse");
    }

    /// Show (or refresh) the scrub popup + crosshair at canvas-x `x`: snap
    /// to the nearest sample *instant* across the chart's visible series
    /// (x distance only) and list every visible series' value at that
    /// instant in the popup — with several series on one chart, picking
    /// "the closest point" would be ambiguous exactly where the lines
    /// cross. `require_snap` (touch) hides the popup when no sample is
    /// within `SNAP_PX`, so a stray swipe doesn't pin it; the mouse snaps
    /// from any distance. Also called after every redraw with the pinned
    /// x (`refresh_pinned_tips`), so a data refresh updates the popup
    /// instead of wiping it.
    fn show_tip(key: &str, x: f64, require_snap: bool) {
        let scales = with_charts(|charts| {
            let chart = charts.get(key)?;
            Some((
                chart.xmin,
                chart.xmax,
                chart.plot_l,
                chart.plot_r,
                chart.plot_t,
                chart.plot_b,
                chart.css_w,
                chart.css_h,
                chart.hidden_series.clone(),
            ))
        });
        let Some((xmin, xmax, plot_l, plot_r, plot_t, plot_b, css_w, css_h, hidden)) = scales
        else {
            return;
        };
        if plot_r <= plot_l {
            return;
        }
        // Nearest sample instant across the visible series, reusing the
        // downsampled points cached by `sync` (no per-move re-extraction).
        let best = LAST_DS.with(|c| {
            let g = c.borrow();
            let (ds, window) = g.as_ref()?;
            let metric = METRICS.iter().find(|m| m.key == key)?;
            let mut best: Option<(f64, i64)> = None;
            for ser in metric.series {
                if hidden.contains(&ser.source) {
                    continue;
                }
                let Some(points) = ds.get(&(key.to_string(), ser.source)) else {
                    continue;
                };
                for (t, _) in points {
                    let px = x_of_t(plot_l, plot_r, xmin, xmax, *t);
                    let d = (px - x).abs();
                    if best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, *t));
                    }
                }
            }
            best.map(|(d, ts)| (d, ts, *window))
        });
        let Some((d, ts, window)) = best else {
            Chart::hide_tip(key);
            return;
        };
        if d > SNAP_PX && require_snap {
            // Touch: require a snap so a stray swipe doesn't pin the tip.
            Chart::hide_tip(key);
            return;
        }
        let px = x_of_t(plot_l, plot_r, xmin, xmax, ts);
        let with_wd = window > DAY_MS;
        let Some(metric) = METRICS.iter().find(|m| m.key == key) else {
            return;
        };
        // One row per visible series that actually has a sample at the
        // crosshair instant (within the snap radius). An unbounded
        // nearest-sample lookup read values from far away — e.g. the CP's
        // first charging sample (7 kW) while scrubbing the idle period
        // before it, where the CP reports 0 (or nothing at all).
        let mut rows = String::new();
        LAST_DS.with(|c| {
            let g = c.borrow();
            let Some((ds, _)) = g.as_ref() else {
                return;
            };
            for ser in metric.series {
                if hidden.contains(&ser.source) {
                    continue;
                }
                let Some(points) = ds.get(&(key.to_string(), ser.source)) else {
                    continue;
                };
                let Some(&(t_near, v)) = points.iter().min_by_key(|(t, _)| t.abs_diff(ts)) else {
                    continue;
                };
                if (x_of_t(plot_l, plot_r, xmin, xmax, t_near) - px).abs() > SNAP_PX {
                    // No sample of this series near the crosshair instant:
                    // no row rather than a value read from far away.
                    continue;
                }
                rows.push_str(&format!(
                    "<span class=\"tip-series\"><span class=\"dot\" style=\"background:{}\"></span>{} <span class=\"tip-val\">{} {}</span></span><br>",
                    ser.color,
                    ser.label,
                    metric.fmt_value(v),
                    metric.unit
                ));
            }
        });
        if rows.is_empty() {
            Chart::hide_tip(key);
            return;
        }
        let tip_html = format!(
            "<span class=\"tip-time\">{}</span><br>{rows}",
            state::fmt_chart_time(ts, with_wd),
        );
        let tip_left = px.clamp(30.0, css_w - 30.0);
        // Pin the popup to the top of the plot area, horizontally on the
        // crosshair (clamped so it never clips the box edges).
        let tip_top = (plot_t + 2.0).min((css_h - 4.0).max(2.0));
        with_charts(|charts| {
            let Some(chart) = charts.get_mut(key) else {
                return;
            };
            chart.tip_px = px;
            dom::set_inner_html(&chart.tip, &tip_html);
            dom::set_style(
                &chart.tip,
                "left",
                &format!("{:.0}px", tip_left + chart.overlay_x),
            );
            dom::set_style(
                &chart.tip,
                "top",
                &format!("{:.0}px", tip_top + chart.overlay_y),
            );
            dom::remove_class(&chart.tip, "hidden");
            // Crosshair at the snapped instant, spanning the plot area.
            dom::set_style(
                &chart.xhair,
                "left",
                &format!("{:.0}px", px + chart.overlay_x),
            );
            dom::set_style(
                &chart.xhair,
                "top",
                &format!("{:.0}px", plot_t + chart.overlay_y),
            );
            dom::set_style(
                &chart.xhair,
                "height",
                &format!("{:.0}px", (plot_b - plot_t).max(0.0)),
            );
            dom::remove_class(&chart.xhair, "hidden");
        });
    }

    fn hide_tip(key: &str) {
        with_charts(|charts| {
            if let Some(chart) = charts.get_mut(key) {
                dom::add_class(&chart.tip, "hidden");
                dom::add_class(&chart.xhair, "hidden");
                chart.tip_px = -1.0;
            }
        });
    }
}

/// Auto-enable/disable metrics that the user has not explicitly toggled:
/// a metric with no data in the current window is hidden (its toggle button
/// is unchecked too), and one with data is shown. A user-toggled metric is
/// left as the user set it. With several series per key, *any* series with
/// data keeps the key enabled.
fn auto_enable() {
    for m in METRICS {
        if state::user_toggled(m.key) {
            continue;
        }
        let on = m
            .series
            .iter()
            .any(|ser| state::has_data(m.key, ser.source));
        if on != state::is_enabled(m.key) {
            state::set_enabled(m.key, on);
            // `metric-toggles` is an element *id*, not a class (`class="seg"`).
            let btns = dom::query_all("#metric-toggles button");
            for i in 0..btns.length() {
                if let Some(b) = btns.item(i) {
                    let b = b.unchecked_into::<web_sys::Element>();
                    if dom::attr(&b, "data-m").as_deref() == Some(m.key) {
                        if on {
                            dom::add_class(&b, "active");
                        } else {
                            dom::remove_class(&b, "active");
                        }
                    }
                }
            }
        }
    }
}

/// Drop charts whose metric is no longer enabled (removes the DOM too).
fn drop_disabled() {
    let to_remove: Vec<String> = with_charts_ref(|charts| {
        charts
            .keys()
            .filter(|k| !state::is_enabled(k.as_str()))
            .cloned()
            .collect()
    });
    with_charts(|charts| {
        for k in to_remove {
            if let Some(chart) = charts.remove(&k)
                && let Some(wrap) = chart
                    .canvas
                    .parent_element()
                    .and_then(|p| p.parent_element())
            {
                wrap.remove();
            }
        }
    });
}

/// Re-show every pinned scrub popup against the freshly drawn data: a data
/// refresh (SSE sample, resize) redraws the canvases and must not wipe the
/// popup the user is reading — it re-snaps to the new nearest instant and
/// updates the values instead. Runs after `set_last_ds`, outside any
/// `with_charts` borrow (`show_tip` takes its own).
fn refresh_pinned_tips() {
    let pinned: Vec<(String, f64)> = with_charts_ref(|charts| {
        charts
            .iter()
            .filter(|(_, ch)| ch.tip_px >= 0.0)
            .map(|(k, ch)| (k.clone(), ch.tip_px))
            .collect()
    });
    for (key, px) in pinned {
        Chart::show_tip(&key, px, false);
    }
}

/// Hide every chart's tooltip (e.g. when the charts are no longer
/// visible): a tooltip pinned by a touch tap must not survive a tab switch.
pub fn hide_all_tips() {
    with_charts(|charts| {
        for ch in charts.values_mut() {
            dom::add_class(&ch.tip, "hidden");
            dom::add_class(&ch.xhair, "hidden");
            ch.tip_px = -1.0;
        }
    });
}

/// Extracts series and their raw-cadence gap flags from the current buffers.
///
/// Each source is downsampled separately so bucketing never mixes CP and mains values.
fn extract_series(metrics: &[&MetricDef]) -> (SeriesMap, GapMap) {
    state::with_state(|s| extract_series_from(&s.metrics, &s.events, metrics, None))
}

fn extract_series_from(
    samples: &[Metrics],
    events: &[EventLogEntry],
    metrics: &[&MetricDef],
    range: Option<(i64, i64)>,
) -> (SeriesMap, GapMap) {
    let regimes = StatusRegimes::new(events);
    let mut ds = HashMap::new();
    let mut gap_map = HashMap::new();
    for m in metrics {
        for ser in m.series {
            let raw: Vec<(i64, f64)> = samples
                .iter()
                .filter_map(|sample| {
                    state::metric_value_of(m.key, ser.source, sample).map(|v| (sample.ts().0, v))
                })
                .collect();
            if raw.is_empty() {
                continue;
            }
            let flags = regimes.gap_flags(&raw);
            let (points, flags): (Vec<(i64, f64)>, Vec<bool>) = raw
                .into_iter()
                .zip(flags)
                .filter(|((ts, _), _)| range.is_none_or(|(from, to)| (from..=to).contains(ts)))
                .unzip();
            if points.is_empty() {
                continue;
            }
            let (points, gaps) = downsample_with_gaps(&points, &flags, MAX_POINTS, m.aggregate);
            let key = (m.key.to_string(), ser.source);
            ds.insert(key.clone(), points);
            gap_map.insert(key, gaps);
        }
    }
    (ds, gap_map)
}

/// Downsamples contiguous spans without mixing values across gaps.
///
/// Uses `max` as a soft cap so every disjoint span remains representable.
fn downsample_with_gaps(
    data: &[(i64, f64)],
    gap_before: &[bool],
    max: usize,
    agg: Aggregate,
) -> (Vec<(i64, f64)>, Vec<bool>) {
    assert!(max > 0);
    assert_eq!(data.len(), gap_before.len());
    if data.len() <= max {
        return (data.to_vec(), gap_before.to_vec());
    }

    let mut low = 1;
    let mut high = data.len();
    while low < high {
        let mid = low + (high - low) / 2;
        if downsample_spans(data, gap_before, mid, agg).0.len() <= max {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    downsample_spans(data, gap_before, low, agg)
}

fn downsample_spans(
    data: &[(i64, f64)],
    gap_before: &[bool],
    bucket: usize,
    agg: Aggregate,
) -> (Vec<(i64, f64)>, Vec<bool>) {
    let mut points = Vec::new();
    let mut gaps = Vec::new();
    let mut start = 0;
    for end in 1..=data.len() {
        if end < data.len() && !gap_before[end] {
            continue;
        }
        let span = &data[start..end];
        for (index, chunk) in span.chunks(bucket).enumerate() {
            let last = *chunk.last().expect("chunk non-empty");
            let value = match agg {
                Aggregate::Last => last.1,
                Aggregate::Average => {
                    chunk.iter().map(|point| point.1).sum::<f64>() / chunk.len() as f64
                }
            };
            points.push((last.0, value));
            gaps.push(index == 0 && gap_before[start]);
        }
        start = end;
    }
    (points, gaps)
}

/// Redraws every enabled chart from the current sample window.
pub fn sync() {
    if zoom_active() {
        return;
    }
    auto_enable();
    drop_disabled();
    let enabled: Vec<&MetricDef> = METRICS
        .iter()
        .filter(|m| state::is_enabled(m.key))
        .collect();
    let (ds, gaps) = extract_series(&enabled);
    let window = state::with_state(|s| s.window);
    for m in &enabled {
        // No chart for a metric without any data point in the window.
        let has_points = m.series.iter().any(|ser| {
            ds.get(&(m.key.to_string(), ser.source))
                .is_some_and(|points| !points.is_empty())
        });
        if !has_points {
            continue;
        }
        with_charts(|charts| {
            let chart = charts
                .entry(m.key.to_string())
                .or_insert_with(|| Chart::new(m));
            draw(chart, m, &ds, &gaps, window, None);
        });
    }
    set_last_ds(ds, window);
    refresh_pinned_tips();
}

/// Selects the current time-scale chip only when no zoom is established.
fn refresh_scale_chip_selection() {
    let window = state::with_state(|s| s.window);
    let zoomed = has_active_zoom();
    let buttons = dom::query_all("#scale-btns button[data-ms]");
    for i in 0..buttons.length() {
        let Some(button) = buttons.item(i) else {
            continue;
        };
        let button = button.unchecked_into::<web_sys::Element>();
        let ms = dom::attr(&button, "data-ms").and_then(|value| value.parse::<i64>().ok());
        if !zoomed && ms == Some(window) {
            dom::add_class(&button, "active");
        } else {
            dom::remove_class(&button, "active");
        }
    }
}

/// Clears the shared zoom or span selection without redrawing.
///
/// Dismisses open tooltips when an established zoom exits.
pub fn clear_zoom() {
    let was_zoomed = has_active_zoom();
    with_zoom(|zoom| {
        zoom.active = None;
        zoom.selection = None;
    });
    hide_selection_overlays();
    clear_presses();
    if was_zoomed {
        hide_all_tips();
    }
    refresh_scale_chip_selection();
}

/// Clears the shared zoom or span selection and redraws the live plots.
pub fn reset_zoom() {
    clear_zoom();
    sync();
}

/// Redraws after a visibility change without clearing an established zoom.
///
/// Cancels a pending selection. Live plots redraw from the latest samples.
pub fn refresh_visibility() {
    if selection_active() {
        clear_selection();
        clear_presses();
    }
    if !has_active_zoom() {
        sync();
        return;
    }
    drop_disabled();
    render_zoom(false);
}

fn clear_selection() {
    with_zoom(|zoom| zoom.selection = None);
    hide_selection_overlays();
}

fn hide_selection_overlays() {
    with_charts(|charts| {
        for chart in charts.values_mut() {
            dom::add_class(&chart.zoom_overlay, "hidden");
        }
    });
}

fn clear_presses() {
    with_charts(|charts| {
        for chart in charts.values_mut() {
            chart.press = None;
        }
    });
}

fn refresh_selection_overlay(key: &str) {
    let overlay = with_selection_ref(|selection| {
        (selection.chart_key == key).then_some((selection.overlay(), selection.scale))
    })
    .flatten();
    let Some(((left, width), scale)) = overlay else {
        return;
    };
    with_charts(|charts| {
        if let Some(chart) = charts.get_mut(key) {
            dom::set_style(
                &chart.zoom_overlay,
                "left",
                &format!("{:.0}px", left + scale.overlay_x),
            );
            dom::set_style(
                &chart.zoom_overlay,
                "top",
                &format!("{:.0}px", scale.plot_t + scale.overlay_y),
            );
            dom::set_style(&chart.zoom_overlay, "width", &format!("{width:.0}px"));
            dom::set_style(
                &chart.zoom_overlay,
                "height",
                &format!("{:.0}px", (scale.plot_b - scale.plot_t).max(0.0)),
            );
            dom::remove_class(&chart.zoom_overlay, "hidden");
        }
    });
}

fn begin_selection(key: &str, press: Press, current_x: f64) {
    if selection_active() {
        return;
    }
    let snapshot =
        with_active_zoom_ref(|zoom| zoom.snapshot.clone()).unwrap_or_else(SampleSnapshot::current);
    let selection = Selection::new(key.to_string(), press, current_x, snapshot);
    with_zoom(|zoom| zoom.selection = Some(selection));
    let _ = with_selection_ref(Selection::render_base);
    Chart::hide_tip(key);
    refresh_selection_overlay(key);
}

fn finish_selection(pointer_id: i32, apply: bool) {
    let finished = with_zoom(|zoom| {
        let selection = zoom.selection.take()?;
        if selection.pointer_id != pointer_id {
            zoom.selection = Some(selection);
            return None;
        }
        if apply && let Some(range) = selection.range() {
            zoom.active = Some(Zoom::new(range, selection.snapshot));
        }
        Some(())
    });
    let Some(()) = finished else {
        return;
    };
    refresh_scale_chip_selection();
    hide_selection_overlays();
    if has_active_zoom() {
        render_zoom(false);
    } else {
        sync();
    }
}

fn render_range(snapshot: &SampleSnapshot, range: (i64, i64), resize: bool) {
    let enabled: Vec<&MetricDef> = METRICS
        .iter()
        .filter(|m| state::is_enabled(m.key))
        .collect();
    let (ds, gaps) =
        extract_series_from(&snapshot.metrics, &snapshot.events, &enabled, Some(range));
    let window = range.1 - range.0;
    for m in &enabled {
        with_charts(|charts| {
            let chart = charts
                .entry(m.key.to_string())
                .or_insert_with(|| Chart::new(m));
            if resize {
                chart.resize();
            }
            draw(chart, m, &ds, &gaps, window, Some(range));
        });
    }
    set_last_ds(ds, window);
    refresh_pinned_tips();
}

fn render_zoom(resize: bool) {
    let _ = with_active_zoom_ref(|zoom| zoom.render(resize));
}

/// Redraws all charts on resize, preserving a frozen zoom when active.
fn redraw_all() {
    if selection_active() {
        clear_selection();
        clear_presses();
    }
    if has_active_zoom() {
        render_zoom(true);
        return;
    }
    let keys: Vec<String> = with_charts_ref(|charts| charts.keys().cloned().collect());
    let metrics: Vec<&MetricDef> = keys
        .iter()
        .filter_map(|k| METRICS.iter().find(|m| m.key == k.as_str()))
        .collect();
    let (ds, gaps) = extract_series(&metrics);
    let window = state::with_state(|s| s.window);
    for m in &metrics {
        with_charts(|charts| {
            if let Some(chart) = charts.get_mut(m.key) {
                chart.resize();
                draw(chart, m, &ds, &gaps, window, None);
            }
        });
    }
    set_last_ds(ds, window);
    refresh_pinned_tips();
}

/// Window `resize` handler (simple, mobile-friendly; no ResizeObserver).
/// The returned `Function` must be kept alive for the page lifetime (the
/// `window.onresize` assignment alone does not hold a Rust reference).
pub fn watch_resizes() -> js_sys::Function {
    let f = dom::closure(|_e| redraw_all());
    dom::window().set_onresize(Some(&f));
    f
}

/// Shared y axis range for the visible series: the data min/max plus
/// headroom on both ends. The scale fully follows the plotted period's
/// actual range — no zero pinning, no fixed ceiling — so variations stay
/// visible (the old zero baseline + 8 kW ceiling flattened them).
fn y_range(data_min: f64, data_max: f64) -> (f64, f64) {
    let mut ymin = data_min;
    let mut ymax = data_max;
    if ymin == ymax {
        ymin -= 1.0;
        ymax += 1.0;
    }
    let span = ymax - ymin;
    ymin -= span * Y_HEADROOM;
    ymax += span * Y_HEADROOM;
    // A constant nonnegative series must not acquire physically impossible
    // negative ticks from the degenerate-range expansion. Normal ranges keep
    // the fully adaptive, two-sided scale (including low-power variations).
    if data_min == data_max && data_min >= 0.0 {
        ymin = ymin.max(0.0);
    }
    (ymin, ymax)
}

/// Preserves the one-hour scale's relative padding at other window sizes.
fn x_slack_ms(window: i64) -> i64 {
    window / 60
}

/// Map a timestamp to css-px x within the plot area (shared by `draw` and
/// the pointer scrub).
fn x_of_t(plot_l: f64, plot_r: f64, xmin: i64, xmax: i64, t: i64) -> f64 {
    if xmax == xmin {
        return plot_l;
    }
    plot_l + (t as f64 - xmin as f64) / (xmax - xmin) as f64 * (plot_r - plot_l)
}

/// Maps a CSS-pixel x coordinate to an epoch-milliseconds timestamp.
///
/// Returns `xmin` for a degenerate scale.
fn t_of_x(plot_l: f64, plot_r: f64, xmin: i64, xmax: i64, x: f64) -> i64 {
    if plot_r <= plot_l || xmax <= xmin {
        return xmin;
    }
    xmin + ((x - plot_l) / (plot_r - plot_l) * (xmax - xmin) as f64).round() as i64
}

/// Chooses a rounded time step targeting about six ticks.
fn x_tick_step(span: i64) -> i64 {
    let raw = span / X_TICK_TARGET;
    X_TICK_STEPS_MS
        .iter()
        .copied()
        .min_by_key(|step| (*step - raw).abs())
        .expect("time steps are non-empty")
}

/// Returns evenly spaced wall-clock ticks inside the inclusive range.
///
/// `offset_ms` is the local UTC offset at `xmin`. Keeping it fixed preserves
/// uniform spacing across the rendered range.
fn x_ticks(xmin: i64, xmax: i64, offset_ms: i64) -> Vec<i64> {
    let step = x_tick_step(xmax - xmin);
    let shifted = xmin + offset_ms;
    let mut first = shifted.div_euclid(step) * step;
    if first < shifted {
        first += step;
    }
    first -= offset_ms;

    let mut ticks = Vec::new();
    for i in 0.. {
        let t = first + i * step;
        if t > xmax {
            break;
        }
        ticks.push(t);
    }
    ticks
}

/// Target number of y ticks across the data range (nice steps yield 3–7).
const Y_TICK_TARGET: usize = 5;

/// Nice tick step (1/2/5 × 10ⁿ) giving roughly `target` ticks across
/// `span`, at least `min_step`. Returns the step and the exact label
/// precision (decimals) it needs — position and precision are chosen
/// together, so labels can never collapse to duplicates.
fn nice_step(span: f64, target: usize, min_step: f64) -> (f64, usize) {
    let raw = (span / target as f64).max(f64::MIN_POSITIVE);
    // magnitude = 10^k, the largest power of ten <= raw; k is tracked as an
    // integer so the decimals come out exact (no log10 float fuzz).
    let mut k = 0i32;
    let mut magnitude = 1.0f64;
    if raw >= 1.0 {
        while magnitude * 10.0 <= raw {
            magnitude *= 10.0;
            k += 1;
        }
    } else {
        while magnitude > raw {
            magnitude /= 10.0;
            k -= 1;
        }
    }
    let normalized = raw / magnitude; // in [1, 10)
    let (nice, k) = if normalized < 1.5 {
        (1.0, k)
    } else if normalized < 3.0 {
        (2.0, k)
    } else if normalized < 7.0 {
        (5.0, k)
    } else {
        (1.0, k + 1) // 10 × 10^k = 1 × 10^(k+1)
    };
    let step = (nice * 10f64.powi(k)).max(min_step);
    // A 1/2/5 × 10^k step needs exactly max(0, -k) decimals; the min_step
    // clamp only ever raises the step to 1.0 (0 decimals). Capped at 6.
    let decimals = if step >= 1.0 {
        0
    } else {
        ((-k).max(0) as usize).min(6)
    };
    (step, decimals)
}

/// Tick positions: multiples of `step` inside [ymin, ymax] (index-based, so
/// no accumulation fuzz; small epsilon on the upper bound).
fn tick_positions(ymin: f64, ymax: f64, step: f64) -> Vec<f64> {
    let first = (ymin / step).ceil() * step;
    let mut ticks = Vec::new();
    for i in 0.. {
        let v = first + i as f64 * step;
        if v > ymax + step * 1e-6 {
            break;
        }
        ticks.push(v);
    }
    if ticks.is_empty() {
        // Nice steps are always smaller than the span, so this cannot
        // happen; never draw zero ticks all the same.
        ticks.push((ymin + ymax) / 2.0);
    }
    ticks
}

/// Y ticks for a chart: nice positions plus the label precision (decimals)
/// they need — one algorithm for every metric. Whole-number metrics (temp,
/// voltage — `u16` on the wire) clamp the step to ≥ 1 so their ticks stay
/// integers and never render impossible decimals.
fn y_ticks(ymin: f64, ymax: f64, integer: bool) -> (Vec<f64>, usize) {
    let (step, decimals) = nice_step(ymax - ymin, Y_TICK_TARGET, if integer { 1.0 } else { 0.0 });
    (tick_positions(ymin, ymax, step), decimals)
}

/// Format a tick label with `decimals` precision.
fn tick_label(v: f64, decimals: usize) -> String {
    format!("{v:.decimals$}")
}

fn draw(
    chart: &mut Chart,
    m: &MetricDef,
    ds: &SeriesMap,
    gaps: &GapMap,
    window: i64,
    fixed_range: Option<(i64, i64)>,
) {
    let ctx = match chart.ctx() {
        Some(c) => c,
        None => return,
    };
    let w = chart.css_w;
    let h = chart.css_h;
    let _ = ctx.set_transform(chart.dpr, 0.0, 0.0, chart.dpr, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, w, h);
    // The scrub popup + crosshair are DOM siblings of the canvas, so a
    // redraw leaves them alone: `sync`/`redraw_all` re-show pinned tips
    // afterwards (`refresh_pinned_tips`) — a data refresh must update the
    // popup the user is reading, not wipe it.

    // The visible series with data, in legend order.
    let series: Vec<RenderedSeries<'_>> = m
        .series
        .iter()
        .filter(|ser| !chart.hidden_series.contains(&ser.source))
        .filter_map(|ser| {
            let key = (m.key.to_string(), ser.source);
            let points = ds.get(&key)?;
            let gap_before = gaps.get(&key).expect("gap flags for extracted series");
            Some((ser, points.as_slice(), gap_before.as_slice()))
        })
        .filter(|(_, points, _)| !points.is_empty())
        .collect();
    if series.is_empty() {
        return;
    }

    // Use the frozen range when zoomed, otherwise the data range plus slack.
    let x0 = series
        .iter()
        .filter_map(|(_, p, _)| p.first())
        .map(|p| p.0)
        .min()
        .expect("non-empty series");
    let x1 = series
        .iter()
        .filter_map(|(_, p, _)| p.last())
        .map(|p| p.0)
        .max()
        .expect("non-empty series");
    let (xmin, xmax) = fixed_range.unwrap_or_else(|| {
        let slack = x_slack_ms(window);
        (x0 - slack, x1 + slack)
    });

    // Y range across all visible series (one shared axis).
    let mut data_min = f64::INFINITY;
    let mut data_max = f64::NEG_INFINITY;
    for (_, points, _) in &series {
        for (_, y) in points.iter() {
            data_min = data_min.min(*y);
            data_max = data_max.max(*y);
        }
    }
    let (ymin, ymax) = y_range(data_min, data_max);

    let plot_l = PAD_L;
    let plot_r = w - PAD_R;
    let plot_t = PAD_T;
    let plot_b = h - PAD_B;
    let x_of = |t: i64| x_of_t(plot_l, plot_r, xmin, xmax, t);
    let y_of = |v: f64| plot_t + (ymax - v) / (ymax - ymin) * (plot_b - plot_t);

    // Remember the x and y scales so pointer scrubbing can snap the
    // crosshair and span the plot area.
    chart.xmin = xmin;
    chart.xmax = xmax;
    chart.plot_l = plot_l;
    chart.plot_r = plot_r;
    chart.plot_t = plot_t;
    chart.plot_b = plot_b;
    chart.ymin = ymin;
    chart.ymax = ymax;

    ctx.set_line_width(1.0);

    // Grid + y ticks: nice positions with matching label precision (see
    // `y_ticks`) — one algorithm for every metric.
    ctx.set_font("11px system-ui, sans-serif");
    let (ticks, decimals) = y_ticks(ymin, ymax, m.integer);
    for v in ticks {
        let y = y_of(v);
        ctx.set_stroke_style_str("rgba(139,152,165,0.15)");
        ctx.begin_path();
        ctx.move_to(plot_l, y);
        ctx.line_to(plot_r, y);
        ctx.stroke();
        ctx.set_fill_style_str("#8b98a5");
        ctx.set_text_align("right");
        ctx.set_text_baseline("middle");
        let _ = ctx.fill_text(&tick_label(v, decimals), plot_l - 5.0, y);
    }

    let offset_ms = state::utc_offset_minutes(xmin) * MINUTE_MS;
    for t in x_ticks(xmin, xmax, offset_ms) {
        let x = x_of_t(plot_l, plot_r, xmin, xmax, t);
        ctx.set_stroke_style_str("rgba(139,152,165,0.15)");
        ctx.begin_path();
        ctx.move_to(x, plot_t);
        ctx.line_to(x, plot_b);
        ctx.stroke();
        let label = if window <= DAY_MS || (t + offset_ms).rem_euclid(DAY_MS) == 0 {
            state::fmt_chart_time(t, window > DAY_MS)
        } else {
            String::new()
        };
        if !label.is_empty() {
            ctx.set_fill_style_str("#8b98a5");
            ctx.set_text_align("center");
            ctx.set_text_baseline("top");
            let _ = ctx.fill_text(&label, x, plot_b + 5.0);
        }
    }

    // Fills first, then lines on top: a series' translucent fill must never
    // wash over another series' line — with nearly-overlapping series (CP vs
    // mains power sit ~0.7 kW apart) that wash made the line colors hard
    // to read. Area fills only for single-series charts: stacked translucent
    // fills of two overlapping series just muddy the chart.
    if series.len() == 1 {
        ctx.set_global_alpha(0.13);
        for (ser, points, gap_before) in &series {
            ctx.set_fill_style_str(ser.color);
            let mut start = 0;
            for end in 1..=points.len() {
                if end < points.len() && !gap_before[end] {
                    continue;
                }
                let span = &points[start..end];
                let (t0, v0) = span[0];
                let (t1, _) = span[span.len() - 1];
                let (sx, sy) = (x_of(t0), y_of(v0));
                let ex = x_of(t1);
                ctx.begin_path();
                ctx.move_to(sx, sy);
                for (t, v) in &span[1..] {
                    ctx.line_to(x_of(*t), y_of(*v));
                }
                ctx.line_to(ex, plot_b);
                ctx.line_to(sx, plot_b);
                ctx.close_path();
                ctx.fill();
                start = end;
            }
        }
        ctx.set_global_alpha(1.0);
    }

    // Raw gap flags survive downsampling, so each contiguous run of samples is one span.
    ctx.set_line_width(1.5);
    ctx.set_line_join("round");
    for (ser, points, gap_before) in &series {
        ctx.set_stroke_style_str(ser.color);
        ctx.begin_path();
        for (i, (t, v)) in points.iter().enumerate() {
            let (x, y) = (x_of(*t), y_of(*v));
            if i == 0 || gap_before[i] {
                ctx.move_to(x, y);
            } else {
                ctx.line_to(x, y);
            }
        }
        ctx.stroke();

        // Samples isolated on both sides also get a dot: with sparse data —
        // e.g. the CP reporting only every ~hour while the EV is disconnected
        // — spanGaps alone would render nothing at all.
        let isolated = isolated_indices(gap_before);
        let sparse_dots = sparse_dot_indices(points, window);
        ctx.set_fill_style_str(ser.color);
        for (i, &(t, v)) in points.iter().enumerate() {
            let show_dot =
                isolated.binary_search(&i).is_ok() || sparse_dots.binary_search(&i).is_ok();
            if show_dot {
                ctx.begin_path();
                let _ = ctx.arc(x_of(t), y_of(v), DOT_RADIUS, 0.0, std::f64::consts::TAU);
                ctx.fill();
            }
        }
    }
}

/// Returns indices of samples with a gap on both sides.
fn isolated_indices(gap_before: &[bool]) -> Vec<usize> {
    (0..gap_before.len())
        .filter(|&i| {
            let prev_close = i > 0 && !gap_before[i];
            let next_close = i + 1 < gap_before.len() && !gap_before[i + 1];
            !prev_close && !next_close
        })
        .collect()
}

/// Returns both endpoints of intervals larger than `window / DOT_GAP_WINDOW_DIVISOR`.
fn sparse_dot_indices(points: &[(i64, f64)], window: i64) -> Vec<usize> {
    let gap_ms = window / DOT_GAP_WINDOW_DIVISOR;
    (0..points.len())
        .filter(|&i| {
            let prev_large = i > 0 && points[i].0 - points[i - 1].0 > gap_ms;
            let next_large = i + 1 < points.len() && points[i + 1].0 - points[i].0 > gap_ms;
            prev_large || next_large
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use charge_system_common_model::{DpmSelection, MeterValueSelection, Ts};
    use web_sys::{Element, PointerEventInit};

    struct BrowserFixture;

    impl BrowserFixture {
        fn new() -> Self {
            Self::reset();
            let host = dom::create("div");
            host.set_id("charts");
            dom::document()
                .body()
                .expect("body")
                .append_child(&host)
                .expect("append #charts");
            Self
        }

        fn reset() {
            with_charts(|charts| charts.clear());
            LAST_DS.with(|ds| *ds.borrow_mut() = None);
            ZOOM.with(|zoom| *zoom.borrow_mut() = ZoomState::default());
            if let Some(host) = dom::el_option("charts") {
                host.remove();
            }
            if let Some(host) = dom::el_option("scale-btns") {
                host.remove();
            }
            state::with_state(|s| *s = state::ClientState::default());
        }

        fn chart_with_samples() -> HtmlCanvasElement {
            state::with_state(|s| {
                s.power = true;
                s.energy = false;
                s.voltage = false;
                s.temp = false;
                s.user_toggled = state::METRIC_KEYS.to_vec();
                s.window = 60 * MINUTE_MS;
                s.metrics = (0..20).map(|i| sample(i * MINUTE_MS)).collect();
            });
            let mut chart = Chart::new(metric("power"));
            chart.dpr = 1.0;
            chart.css_w = 400.0;
            chart.css_h = 200.0;
            chart.size_canvas();
            let canvas = chart.canvas.clone();
            with_charts(|charts| {
                charts.insert("power".to_string(), chart);
            });
            sync();
            canvas
        }

        fn touch(canvas: &HtmlCanvasElement, kind: &str, id: i32, x: f64, y: f64) {
            let rect = canvas.get_bounding_client_rect();
            let init = PointerEventInit::new();
            init.set_bubbles(true);
            init.set_cancelable(true);
            init.set_pointer_id(id);
            init.set_pointer_type("touch");
            init.set_client_x((rect.left() + x).round() as i32);
            init.set_client_y((rect.top() + y).round() as i32);
            let event = PointerEvent::new_with_event_init_dict(kind, &init).expect("pointer event");
            canvas
                .dispatch_event(&event)
                .expect("dispatch pointer event");
        }
    }

    impl Drop for BrowserFixture {
        fn drop(&mut self) {
            Self::reset();
        }
    }

    fn sample(t: i64) -> Metrics {
        Metrics::MeterValues(MeterValueSelection {
            ts: Ts(t),
            energy: Some(t as u64),
            power: Some(5_000),
            voltage: Some(230),
            temperature: Some(25),
        })
    }

    fn dpm_sample(t: i64) -> Metrics {
        Metrics::DpmData(DpmSelection {
            ts: Ts(t),
            power: Some(6_000),
            voltage: Some(230),
        })
    }

    fn metric(key: &str) -> &'static MetricDef {
        METRICS.iter().find(|m| m.key == key).unwrap()
    }

    fn legend_items() -> Vec<Element> {
        let nodes = dom::query_all("#charts .chart-legend-item");
        (0..nodes.length())
            .map(|i| {
                nodes
                    .item(i)
                    .expect("legend item")
                    .dyn_into::<Element>()
                    .expect("legend element")
            })
            .collect()
    }

    fn add_scale_chips(current: i64) {
        let host = dom::create("div");
        host.set_id("scale-btns");
        for (name, ms) in [("current", current), ("other", DAY_MS)] {
            let button = dom::create("button");
            button.set_id(&format!("scale-test-{name}"));
            button
                .set_attribute("data-ms", &ms.to_string())
                .expect("data-ms");
            if ms == current {
                dom::add_class(&button, "active");
            }
            host.append_child(&button).expect("scale chip");
        }
        dom::document()
            .body()
            .expect("body")
            .append_child(&host)
            .expect("append #scale-btns");
    }

    fn scale_chip_active(name: &str) -> bool {
        let chip = dom::el_html(&format!("scale-test-{name}"));
        dom::has_class(chip.unchecked_ref::<Element>(), "active")
    }

    /// Build points from inter-sample spacings (seconds→ms), starting at t=0.
    fn pts(spacings_s: &[i64]) -> Vec<(i64, f64)> {
        let mut t = 0i64;
        let mut out = vec![(0, 1.0)];
        for &s in spacings_s {
            t += s * 1000;
            out.push((t, 1.0));
        }
        out
    }

    #[test]
    fn selection_range_uses_drag_bounds() {
        let scale = ChartScale {
            xmin: 0,
            xmax: 1_000,
            plot_l: 0.0,
            plot_r: 100.0,
            plot_t: 10.0,
            plot_b: 110.0,
            overlay_x: 5.0,
            overlay_y: 6.0,
        };
        let press = Press {
            id: 7,
            x: 20.0,
            y: 10.0,
            scale,
        };
        let mut selection =
            Selection::new("power".to_string(), press, 80.0, SampleSnapshot::default());
        assert_eq!(selection.range(), Some((200, 800)));
        assert_eq!(selection.overlay(), (20.0, 60.0));

        selection.set_position(0.0);
        assert_eq!(selection.range(), Some((0, 200)));
        assert_eq!(selection.overlay(), (0.0, 20.0));

        selection.set_position(25.0);
        assert_eq!(selection.range(), None);

        let press = Press {
            scale: ChartScale {
                plot_r: 0.0,
                ..scale
            },
            ..press
        };
        let selection = Selection::new("power".to_string(), press, 80.0, SampleSnapshot::default());
        assert_eq!(selection.range(), None);
    }

    #[test]
    fn time_axis_strip_moves_the_tooltip_instead_of_zooming() {
        let scale = ChartScale {
            xmin: 0,
            xmax: 1_000,
            plot_l: 0.0,
            plot_r: 100.0,
            plot_t: 10.0,
            plot_b: 110.0,
            overlay_x: 5.0,
            overlay_y: 6.0,
        };
        let press = |y| Press {
            id: 7,
            x: 20.0,
            y,
            scale,
        };

        let above = press(scale.plot_b - SCRUB_AXIS_MARGIN_PX - 1.0);
        assert!(!above.is_zoom_drag(above.x, above.y));
        assert!(above.is_zoom_drag(above.x + ZOOM_MIN_SPAN_PX, above.y));
        assert!(!above.is_zoom_drag(above.x + ZOOM_MIN_SPAN_PX, above.y + ZOOM_MIN_SPAN_PX));

        for y in [
            scale.plot_b - SCRUB_AXIS_MARGIN_PX,
            scale.plot_b,
            scale.plot_b + PAD_B,
        ] {
            let in_strip = press(y);
            assert!(!in_strip.is_zoom_drag(in_strip.x + 100.0, y));
        }

        let in_strip = press(scale.plot_b);
        assert!(!in_strip.is_zoom_drag(in_strip.x + 100.0, scale.plot_t));
    }

    #[test]
    fn extract_series_filters_to_the_requested_range() {
        let samples = vec![
            sample(0),
            sample(500),
            sample(1_000),
            sample(1_500),
            sample(2_000),
        ];
        let (ds, _) = extract_series_from(&samples, &[], &[metric("power")], Some((500, 1_500)));
        let points = &ds[&("power".to_string(), MetricSource::MeterValues)];
        assert_eq!(points.as_slice(), &[(500, 5.0), (1_000, 5.0), (1_500, 5.0)]);
    }

    #[test]
    fn extract_series_uses_raw_history_before_filtering_the_range() {
        let samples = vec![
            sample(0),
            sample(150_000),
            sample(300_000),
            sample(7_500_000),
        ];
        let (ds, gaps) = extract_series_from(
            &samples,
            &[],
            &[metric("power")],
            Some((300_000, 7_500_000)),
        );
        let key = ("power".to_string(), MetricSource::MeterValues);
        assert_eq!(ds[&key].as_slice(), &[(300_000, 5.0), (7_500_000, 5.0)]);
        assert_eq!(gaps[&key], vec![false, true]);
    }

    #[test]
    fn extract_series_estimates_each_source_cadence_independently() {
        let samples = vec![
            sample(0),
            Metrics::DpmData(DpmSelection {
                ts: Ts(0),
                power: Some(6_000),
                voltage: Some(230),
            }),
            sample(150_000),
            sample(300_000),
            Metrics::DpmData(DpmSelection {
                ts: Ts(900_000),
                power: Some(6_000),
                voltage: Some(230),
            }),
            Metrics::DpmData(DpmSelection {
                ts: Ts(1_800_000),
                power: Some(6_000),
                voltage: Some(230),
            }),
            Metrics::DpmData(DpmSelection {
                ts: Ts(2_700_000),
                power: Some(6_000),
                voltage: Some(230),
            }),
            sample(7_500_000),
        ];
        let (ds, gaps) = extract_series_from(&samples, &[], &[metric("power")], None);
        let cp = ("power".to_string(), MetricSource::MeterValues);
        let dpm = ("power".to_string(), MetricSource::DpmData);
        assert_eq!(ds[&cp].len(), 4);
        assert_eq!(gaps[&cp], vec![false, false, false, true]);
        assert_eq!(ds[&dpm].len(), 4);
        assert_eq!(gaps[&dpm], vec![false; 4]);
    }

    #[test]
    fn extract_series_resets_each_source_cadence_at_status_boundaries() {
        let samples = vec![
            sample(0),
            dpm_sample(0),
            sample(150_000),
            sample(300_000),
            dpm_sample(300_000),
            sample(450_000),
            sample(600_000),
            dpm_sample(600_000),
            sample(1_500_000),
            sample(2_400_000),
            dpm_sample(2_400_000),
            dpm_sample(4_200_000),
        ];
        let events = vec![
            event(600_000, ChargeStatus::Available),
            event(0, ChargeStatus::Preparing),
        ];
        let (_, gaps) = extract_series_from(&samples, &events, &[metric("power")], None);
        let cp = ("power".to_string(), MetricSource::MeterValues);
        let dpm = ("power".to_string(), MetricSource::DpmData);
        assert_eq!(
            gaps[&cp],
            vec![false, false, false, false, true, false, false]
        );
        assert_eq!(gaps[&dpm], vec![false, false, true, false, false]);
    }

    fn event(ts: i64, status: ChargeStatus) -> EventLogEntry {
        EventLogEntry { ts: Ts(ts), status }
    }

    fn flags(spacings_s: &[i64], events: &[EventLogEntry]) -> Vec<bool> {
        StatusRegimes::new(events).gap_flags(&pts(spacings_s))
    }

    #[test]
    fn gap_flags_keep_uniform_cadences_connected() {
        assert_eq!(flags(&[], &[]), vec![false]);
        assert!(flags(&[150; 10], &[]).iter().all(|gap| !gap));
        assert!(flags(&[4126; 10], &[]).iter().all(|gap| !gap));
        assert!(flags(&[7200; 10], &[]).iter().all(|gap| !gap));
    }

    #[test]
    fn gap_flags_adapt_to_a_new_cadence_from_trailing_intervals() {
        assert_eq!(
            flags(&[150, 150, 900, 900, 900], &[]),
            vec![false, false, false, true, true, false]
        );
    }

    #[test]
    fn gap_flags_mark_a_true_outage() {
        let gaps = flags(&[150, 150, 150, 7200, 150, 150], &[]);
        assert!(!gaps[3]);
        assert!(gaps[4]);
        assert!(!gaps[5]);
    }

    #[test]
    fn gap_flags_break_at_available_regime_transitions() {
        let events = vec![
            event(3_000_000, ChargeStatus::Preparing),
            event(300_000, ChargeStatus::Available),
            event(0, ChargeStatus::Preparing),
        ];
        let points = vec![
            (0, 1.0),
            (150_000, 1.0),
            (300_000, 1.0),
            (1_200_000, 1.0),
            (2_100_000, 1.0),
            (3_000_000, 1.0),
        ];
        assert_eq!(
            StatusRegimes::new(&events).gap_flags(&points),
            vec![false, false, true, false, false, true]
        );
    }

    #[test]
    fn gap_flags_ignore_repeated_and_connected_status_changes() {
        let events = vec![
            event(400_000, ChargeStatus::Charging),
            event(300_000, ChargeStatus::Preparing),
            event(200_000, ChargeStatus::Preparing),
            event(100_000, ChargeStatus::Available),
            event(0, ChargeStatus::Available),
        ];
        let regimes = StatusRegimes::new(&events);
        assert_eq!(regimes.starts, vec![(200_000, 1)]);
        assert_eq!(regimes.at(0), 0);
        assert_eq!(regimes.at(100_000), 0);
        assert_eq!(regimes.at(199_999), 0);
        assert_eq!(regimes.at(200_000), 1);
        assert_eq!(regimes.at(400_000), 1);
    }

    #[test]
    fn gap_flags_use_the_latest_boundary_at_equal_timestamps() {
        let events = vec![
            event(100_000, ChargeStatus::Preparing),
            event(100_000, ChargeStatus::Available),
            event(0, ChargeStatus::Preparing),
        ];
        let regimes = StatusRegimes::new(&events);
        assert_eq!(regimes.starts, vec![(100_000, 1), (100_000, 2)]);
        assert_eq!(regimes.at(99_999), 0);
        assert_eq!(regimes.at(100_000), 2);
    }

    #[test]
    fn gap_flags_handle_truncated_event_history() {
        let events = vec![event(100_000, ChargeStatus::Available)];
        let regimes = StatusRegimes::new(&events);
        assert!(regimes.starts.is_empty());
        assert_eq!(regimes.at(0), 0);
        assert_eq!(regimes.at(100_000), 0);
        assert_eq!(
            flags(&[150, 150, 900], &events),
            vec![false, false, false, true]
        );
    }

    #[test]
    fn isolated_indices_mark_only_fully_isolated_samples() {
        assert_eq!(isolated_indices(&[false]), vec![0]);
        assert!(isolated_indices(&[false, false, false]).is_empty());
        assert_eq!(
            isolated_indices(&[false, false, false, true, true, false, false]),
            vec![3]
        );
        assert!(isolated_indices(&[false, false, false, true, false, false]).is_empty());
        assert!(isolated_indices(&[]).is_empty());
    }

    #[test]
    fn sparse_dot_indices_mark_large_interval_endpoints() {
        let p = pts(&[150, 150, 7200, 150, 150]);
        assert_eq!(sparse_dot_indices(&p, 2 * HOUR_MS), vec![2, 3]);
        assert!(sparse_dot_indices(&p, DAY_MS).is_empty());
        assert!(sparse_dot_indices(&pts(&[150; 10]), 2 * HOUR_MS).is_empty());
        assert!(sparse_dot_indices(&pts(&[720]), 2 * HOUR_MS).is_empty());
    }

    #[test]
    fn sparse_dot_indices_cover_consecutive_intervals_without_duplicates() {
        let p = pts(&[7200, 7200, 7200]);
        assert_eq!(sparse_dot_indices(&p, 2 * HOUR_MS), vec![0, 1, 2, 3]);
        assert!(sparse_dot_indices(&pts(&[]), 2 * HOUR_MS).is_empty());
    }

    #[test]
    fn x_slack_scales_with_the_selected_window() {
        assert_eq!(x_slack_ms(10 * MINUTE_MS), 10_000);
        assert_eq!(x_slack_ms(HOUR_MS), MINUTE_MS);
        assert_eq!(x_slack_ms(DAY_MS), 24 * MINUTE_MS);
    }

    #[test]
    fn x_tick_step_uses_rounded_durations() {
        assert_eq!(x_tick_step(197 * MINUTE_MS), 30 * MINUTE_MS);
        assert_eq!(x_tick_step(DAY_MS), 6 * HOUR_MS);
        assert_eq!(x_tick_step(10 * MINUTE_MS), 2 * MINUTE_MS);
        assert_eq!(x_tick_step(7 * DAY_MS), DAY_MS);
    }

    #[test]
    fn x_ticks_are_rounded_and_uniformly_spaced() {
        let ticks = x_ticks(7 * MINUTE_MS, 197 * MINUTE_MS, 0);
        assert_eq!(
            ticks,
            vec![
                30 * MINUTE_MS,
                60 * MINUTE_MS,
                90 * MINUTE_MS,
                120 * MINUTE_MS,
                150 * MINUTE_MS,
                180 * MINUTE_MS,
            ]
        );
        assert!(
            ticks
                .windows(2)
                .all(|pair| pair[1] - pair[0] == 30 * MINUTE_MS)
        );
    }

    #[test]
    fn x_ticks_align_to_local_midnight() {
        let ticks = x_ticks(0, 7 * DAY_MS, HOUR_MS);
        assert_eq!(ticks.first(), Some(&(DAY_MS - HOUR_MS)));
        assert_eq!(ticks.last(), Some(&(7 * DAY_MS - HOUR_MS)));
        assert!(ticks.windows(2).all(|pair| pair[1] - pair[0] == DAY_MS));
        assert!(ticks.iter().all(|t| (t + HOUR_MS).rem_euclid(DAY_MS) == 0));
    }

    #[test]
    fn x_ticks_cover_short_ranges() {
        assert_eq!(
            x_ticks(MINUTE_MS / 2, MINUTE_MS + MINUTE_MS / 2, 0),
            vec![MINUTE_MS]
        );
    }

    #[test]
    fn x_ticks_stay_inside_varied_ranges() {
        for span in [
            MINUTE_MS,
            10 * MINUTE_MS,
            197 * MINUTE_MS,
            DAY_MS,
            7 * DAY_MS,
        ] {
            for offset in [0, HOUR_MS, -7 * MINUTE_MS] {
                let ticks = x_ticks(0, span, offset);
                assert!(!ticks.is_empty(), "span={span}, offset={offset}");
                assert!(
                    ticks.iter().all(|t| *t >= 0 && *t <= span),
                    "span={span}, offset={offset}, ticks={ticks:?}"
                );
                let step = x_tick_step(span);
                assert!(ticks.windows(2).all(|pair| pair[1] - pair[0] == step));
            }
        }
    }

    #[test]
    fn nice_step_picks_1_2_5_steps_with_exact_precision() {
        let check = |span: f64, min_step: f64, want_step: f64, want_decimals: usize| {
            let (step, decimals) = nice_step(span, Y_TICK_TARGET, min_step);
            assert!(
                (step - want_step).abs() < 1e-12,
                "step {step} != {want_step}"
            );
            assert_eq!(decimals, want_decimals);
        };
        // Charging power range: 0.2 kW step, 1 decimal.
        check(0.84, 0.0, 0.2, 1);
        // Overnight range (other loads only): 0.02 kW step, 2 decimals.
        check(0.12, 0.0, 0.02, 2);
        // Whole-number metrics clamp the step to >= 1 (0 decimals).
        check(1.16, 1.0, 1.0, 0);
        check(4.64, 1.0, 1.0, 0);
        // Wide range: coarse step, no decimals.
        check(52.0, 0.0, 10.0, 0);
    }

    #[test]
    fn tick_positions_are_step_multiples_inside_the_range() {
        let ticks = tick_positions(6.9424, 7.7776, 0.2);
        let want = [7.0, 7.2, 7.4, 7.6];
        assert_eq!(ticks.len(), want.len());
        for (v, w) in ticks.iter().zip(want) {
            assert!((v - w).abs() < 1e-9, "tick {v} != {w}");
        }
        // Overnight range: 0.02 steps.
        let ticks = tick_positions(0.3036, 0.4164, 0.02);
        assert_eq!(ticks.len(), 5);
        assert!((ticks[0] - 0.32).abs() < 1e-9);
        assert!((ticks[4] - 0.40).abs() < 1e-9);
    }

    #[test]
    fn y_ticks_unifies_integer_and_fractional_metrics() {
        // Whole-number metrics: integer positions, whole labels.
        let (ticks, decimals) = y_ticks(24.92, 26.08, true);
        assert_eq!(decimals, 0);
        assert_eq!(ticks, vec![25.0, 26.0]);
        // Fractional metrics: nice positions, precision from the step.
        let (ticks, decimals) = y_ticks(6.9424, 7.7776, false);
        assert_eq!(decimals, 1);
        let labels: Vec<String> = ticks.iter().map(|v| tick_label(*v, decimals)).collect();
        assert_eq!(labels, vec!["7.0", "7.2", "7.4", "7.6"]);
        // Narrow range: labels stay distinct (position + precision chosen
        // together).
        let (ticks, decimals) = y_ticks(0.3036, 0.4164, false);
        assert_eq!(decimals, 2);
        let labels: Vec<String> = ticks.iter().map(|v| tick_label(*v, decimals)).collect();
        let unique: std::collections::HashSet<&String> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "duplicate labels: {labels:?}");
    }

    #[test]
    fn tick_label_formats_with_the_given_precision() {
        assert_eq!(tick_label(7.0, 1), "7.0");
        assert_eq!(tick_label(0.32, 2), "0.32");
        assert_eq!(tick_label(25.0, 0), "25");
        assert_eq!(tick_label(1234.0, 0), "1234");
    }

    #[test]
    fn y_range_follows_the_data_with_two_sided_headroom() {
        // Charging (CP 7.0 / mains 7.72 kW): the variations around the
        // ~7.4 kW charging power stay visible instead of being flattened
        // against a zero baseline.
        let (ymin, ymax) = y_range(7.0, 7.72);
        let span = 0.72;
        assert!((ymin - (7.0 - span * Y_HEADROOM)).abs() < 1e-9);
        assert!((ymax - (7.72 + span * Y_HEADROOM)).abs() < 1e-9);
        // Overnight on other loads only: the scale zooms to the actual range
        // instead of squashing against the old 8 kW floor.
        let (ymin, ymax) = y_range(0.30, 0.42);
        let span = 0.12;
        assert!((ymin - (0.30 - span * Y_HEADROOM)).abs() < 1e-9);
        assert!((ymax - (0.42 + span * Y_HEADROOM)).abs() < 1e-9);
        // Constant data: degenerate range expanded around the value.
        let (ymin, ymax) = y_range(5.0, 5.0);
        assert!((ymin - (4.0 - 2.0 * Y_HEADROOM)).abs() < 1e-9);
        assert!((ymax - (6.0 + 2.0 * Y_HEADROOM)).abs() < 1e-9);
    }

    #[test]
    fn y_range_constant_nonnegative_never_goes_negative() {
        for value in [0.0, 0.32, 5.0, 230.0] {
            let (ymin, ymax) = y_range(value, value);
            assert!(ymin >= 0.0, "value {value}: ymin {ymin}");
            assert!(ymax > value, "value {value}: ymax {ymax}");
        }
        // Non-degenerate low-power ranges retain their adaptive lower headroom.
        let (ymin, _) = y_range(0.30, 0.42);
        assert!(ymin > 0.0 && ymin < 0.30);
    }

    #[test]
    fn y_range_voltage_regression() {
        // Unchanged behavior for the already-adaptive metrics.
        let (ymin, ymax) = y_range(230.0, 234.0);
        let span = 4.0;
        assert!((ymin - (230.0 - span * Y_HEADROOM)).abs() < 1e-9);
        assert!((ymax - (234.0 + span * Y_HEADROOM)).abs() < 1e-9);
    }

    #[test]
    fn tooltip_value_format() {
        assert_eq!(metric("voltage").fmt_value(230.0), "230");
        assert_eq!(metric("temp").fmt_value(24.0), "24");
        assert_eq!(metric("power").fmt_value(3.5), "3.500");
        assert_eq!(metric("energy").fmt_value(12.25), "12.250");
    }

    #[test]
    fn extract_series_downsamples_sources_independently() {
        let samples: Vec<Metrics> = (0..1_400)
            .flat_map(|i| {
                let ts = Ts(i * 150_000);
                [
                    Metrics::MeterValues(MeterValueSelection {
                        ts,
                        power: Some(7_000),
                        ..Default::default()
                    }),
                    Metrics::DpmData(DpmSelection {
                        ts,
                        power: Some(7_720),
                        ..Default::default()
                    }),
                ]
            })
            .collect();
        let (ds, gaps) = extract_series_from(&samples, &[], &[metric("power")], None);
        for (source, expected) in [
            (MetricSource::MeterValues, 7.0),
            (MetricSource::DpmData, 7.72),
        ] {
            let key = ("power".to_string(), source);
            let points = &ds[&key];
            assert_eq!(points.len(), MAX_POINTS);
            assert!(
                points
                    .iter()
                    .all(|(_, value)| (value - expected).abs() < 1e-9)
            );
            assert!(gaps[&key].iter().all(|gap| !gap));
        }
    }

    #[test]
    fn downsample_preserves_points_and_flags_without_bucketing() {
        let data = [(0, 1.0), (1, 2.0)];
        let gaps = [false, true];
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, MAX_POINTS, Aggregate::Average);
        assert_eq!(points, data);
        assert_eq!(out_gaps, gaps);
    }

    #[test]
    fn downsample_averages_each_bucket() {
        let data: Vec<(i64, f64)> = (0..10).map(|i| (i, i as f64)).collect();
        let gaps = vec![false; data.len()];
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, 3, Aggregate::Average);
        assert_eq!(points, vec![(3, 1.5), (7, 5.5), (9, 8.5)]);
        assert_eq!(out_gaps, vec![false; 3]);
    }

    #[test]
    fn downsample_last_keeps_the_bucket_last_value() {
        let data: Vec<(i64, f64)> = (0..10).map(|i| (i, i as f64)).collect();
        let gaps = vec![false; data.len()];
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, 3, Aggregate::Last);
        assert_eq!(points, vec![(3, 3.0), (7, 7.0), (9, 9.0)]);
        assert_eq!(out_gaps, vec![false; 3]);
    }

    #[test]
    fn downsample_splits_buckets_at_gaps() {
        let data: Vec<(i64, f64)> = (0..11).map(|i| (i, i as f64)).collect();
        let mut gaps = vec![false; data.len()];
        gaps[5] = true;
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, 3, Aggregate::Average);
        assert_eq!(points, vec![(4, 2.0), (9, 7.0), (10, 10.0)]);
        assert_eq!(out_gaps, vec![false, true, false]);
    }

    #[test]
    fn downsample_never_averages_across_gaps() {
        let data: Vec<(i64, f64)> = (0..11).map(|i| (i, i as f64)).collect();
        let mut gaps = vec![false; data.len()];
        gaps[5] = true;
        let (points, out_gaps) = downsample_spans(&data, &gaps, 4, Aggregate::Average);
        assert_eq!(points, vec![(3, 1.5), (4, 4.0), (8, 6.5), (10, 9.5)]);
        assert_eq!(out_gaps, vec![false, false, true, false]);
    }

    #[test]
    fn downsample_last_never_crosses_gaps() {
        let data: Vec<(i64, f64)> = (0..11).map(|i| (i, i as f64)).collect();
        let mut gaps = vec![false; data.len()];
        gaps[5] = true;
        let (points, out_gaps) = downsample_spans(&data, &gaps, 4, Aggregate::Last);
        assert_eq!(points, vec![(3, 3.0), (4, 4.0), (8, 8.0), (10, 10.0)]);
        assert_eq!(out_gaps, vec![false, false, true, false]);
    }

    #[test]
    fn downsample_preserves_more_spans_than_the_soft_cap() {
        let data: Vec<(i64, f64)> = (0..5).map(|i| (i, i as f64)).collect();
        let gaps = [false, true, true, true, true];
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, 2, Aggregate::Last);
        assert_eq!(points.len(), 5);
        assert_eq!(out_gaps, gaps);

        let data: Vec<(i64, f64)> = (0..=MAX_POINTS).map(|i| (i as i64, i as f64)).collect();
        let mut gaps = vec![true; data.len()];
        gaps[0] = false;
        let (points, out_gaps) = downsample_with_gaps(&data, &gaps, MAX_POINTS, Aggregate::Last);
        assert_eq!(points.len(), MAX_POINTS + 1);
        assert_eq!(out_gaps, gaps);
    }

    /// Regression: the scrub popup is a `div`, not a canvas. Creating it as an
    /// `HtmlCanvasElement` made `dyn_into` fail and panicked the whole app on
    /// the first Metrics-tab render (wedge: `CHARTS` left borrowed).
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn chart_creation_builds_tip_div() {
        let _fixture = BrowserFixture::new();
        static SERIES: &[SeriesDef] = &[SeriesDef {
            source: MetricSource::MeterValues,
            label: "CP",
            color: "#4cc38a",
        }];
        let def = MetricDef {
            key: "test",
            label: "Test",
            unit: "kW",
            integer: false,
            aggregate: Aggregate::Average,
            series: SERIES,
        };
        let c = Chart::new(&def);
        let tip = c.tip.unchecked_ref::<Element>();
        assert_eq!(tip.tag_name(), "DIV");
        assert!(tip.class_list().contains("chart-tip"));
        assert!(tip.class_list().contains("hidden"));
        let xhair = c.xhair.unchecked_ref::<Element>();
        assert_eq!(xhair.tag_name(), "DIV");
        assert!(xhair.class_list().contains("chart-xhair"));
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn single_series_legend_is_display_only() {
        let _fixture = BrowserFixture::new();
        let _chart = Chart::new(metric("energy"));
        let items = legend_items();
        assert_eq!(items.len(), 1);
        assert!(!dom::has_class(&items[0], "clickable"));
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn multi_series_legend_is_clickable() {
        let _fixture = BrowserFixture::new();
        let _chart = Chart::new(metric("power"));
        let items = legend_items();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| dom::has_class(item, "clickable")));
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn chart_sync_renders_enabled_metrics() {
        let _fixture = BrowserFixture::new();
        state::with_state(|s| {
            s.power = true;
            s.energy = false;
            s.voltage = false;
            s.temp = true;
            // All keys count as user-toggled so auto_enable leaves the flags
            // exactly as set here.
            s.user_toggled = state::METRIC_KEYS.to_vec();
            s.window = 10 * MINUTE_MS;
            s.metrics = (0..20).map(sample).collect();
        });
        sync();
        with_charts_ref(|charts| {
            let mut keys = charts.keys().map(String::as_str).collect::<Vec<_>>();
            keys.sort_unstable();
            assert_eq!(keys, vec!["power", "temp"]);
            let power = charts.get("power").expect("power chart");
            assert_eq!(power.xmin, -10_000);
            assert_eq!(power.xmax, 19 + 10_000);
            assert!(x_of_t(power.plot_l, power.plot_r, power.xmin, power.xmax, 0) > power.plot_l);
            for c in charts.values() {
                assert_eq!(
                    c.canvas.parent_element().map(|p| p.tag_name()),
                    Some("DIV".to_string())
                );
            }
        });
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn canvas_preserves_gap_spans_and_isolated_dots() {
        let _fixture = BrowserFixture::new();
        let mut chart = Chart::new(metric("temp"));
        chart.dpr = 1.0;
        chart.css_w = 400.0;
        chart.css_h = 200.0;
        chart.size_canvas();

        let key = ("temp".to_string(), MetricSource::MeterValues);
        let mut ds = SeriesMap::new();
        ds.insert(
            key.clone(),
            vec![(0, 10.0), (100, 20.0), (200, 10.0), (300, 20.0)],
        );
        let render = |chart: &mut Chart, flags: &[bool]| {
            let mut gaps = GapMap::new();
            gaps.insert(key.clone(), flags.to_vec());
            draw(chart, metric("temp"), &ds, &gaps, DAY_MS, Some((0, 300)));
        };
        let pixel = |chart: &Chart, x: f64, y: f64| {
            let image = chart
                .ctx()
                .expect("canvas context")
                .get_image_data(x.round(), y.round(), 1.0, 1.0)
                .expect("canvas pixel");
            let data = image.data();
            [data[0], data[1], data[2], data[3]]
        };

        render(&mut chart, &[false; 4]);
        let (plot_l, plot_r, plot_t, plot_b) =
            (chart.plot_l, chart.plot_r, chart.plot_t, chart.plot_b);
        let (xmin, xmax, ymin, ymax) = (chart.xmin, chart.xmax, chart.ymin, chart.ymax);
        let x_of = |t| x_of_t(plot_l, plot_r, xmin, xmax, t);
        let y_of = |v| plot_t + (ymax - v) / (ymax - ymin) * (plot_b - plot_t);
        let line_x = x_of(150);
        let line_y = y_of(15.0);
        let fill_y = plot_b - 4.0;
        let dot_x = x_of(200);
        let dot_y = y_of(10.0) - 1.5;
        let connected_line = pixel(&chart, line_x, line_y);
        let connected_fill = pixel(&chart, line_x, fill_y);

        render(&mut chart, &[false, false, true, true]);
        let broken_line = pixel(&chart, line_x, line_y);
        let broken_fill = pixel(&chart, line_x, fill_y);
        let isolated_dot = pixel(&chart, dot_x, dot_y);
        assert_ne!(connected_line, broken_line);
        assert_eq!(broken_line[3], 0);
        assert!(connected_fill[3] > 0);
        assert_eq!(broken_fill[3], 0);

        render(&mut chart, &[false, false, true, false]);
        let connected_dot = pixel(&chart, dot_x, dot_y);
        assert!(isolated_dot[3] > connected_dot[3]);
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn touch_gestures_respect_the_time_axis_scrub_strip() {
        let _fixture = BrowserFixture::new();
        let canvas = BrowserFixture::chart_with_samples();
        let geometry = || {
            with_charts_ref(|charts| {
                let chart = charts.get("power").expect("power chart");
                let scale = chart.scale();
                let from_x = x_of_t(
                    scale.plot_l,
                    scale.plot_r,
                    scale.xmin,
                    scale.xmax,
                    5 * MINUTE_MS,
                );
                let to_x = x_of_t(
                    scale.plot_l,
                    scale.plot_r,
                    scale.xmin,
                    scale.xmax,
                    15 * MINUTE_MS,
                );
                (scale, from_x, to_x)
            })
        };
        let tip_is_open = || {
            with_charts_ref(|charts| {
                let chart = charts.get("power").expect("power chart");
                !chart.tip.class_list().contains("hidden") && chart.tip_px >= 0.0
            })
        };
        let tip_x = || with_charts_ref(|charts| charts.get("power").expect("power chart").tip_px);

        let (scale, from_x, to_x) = geometry();
        let above_y = scale.plot_t + 20.0;
        BrowserFixture::touch(&canvas, "pointerdown", 1, from_x, above_y);
        assert!(tip_is_open());
        BrowserFixture::touch(&canvas, "pointerup", 1, from_x, above_y);
        assert!(!zoom_active());
        assert!(tip_is_open());

        Chart::hide_tip("power");
        BrowserFixture::touch(&canvas, "pointerdown", 2, from_x, above_y);
        BrowserFixture::touch(&canvas, "pointermove", 2, to_x, above_y);
        assert!(selection_active());
        assert!(!tip_is_open());
        BrowserFixture::touch(&canvas, "pointerup", 2, to_x, above_y);
        assert!(has_active_zoom());
        assert!(!selection_active());

        reset_zoom();
        let (scale, from_x, to_x) = geometry();
        for (id, y) in [
            (3, scale.plot_b - SCRUB_AXIS_MARGIN_PX + 1.0),
            (4, scale.plot_b + 5.0),
        ] {
            Chart::hide_tip("power");
            BrowserFixture::touch(&canvas, "pointerdown", id, from_x, y);
            BrowserFixture::touch(&canvas, "pointermove", id, to_x, y);
            assert!(!zoom_active());
            assert!(tip_is_open());
            assert!((tip_x() - to_x).abs() < 0.01);
            BrowserFixture::touch(&canvas, "pointerup", id, to_x, y);
            assert!(!has_active_zoom());
            assert!(tip_is_open());
        }
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn zoom_freezes_sync_and_tracks_scale_chips() {
        let _fixture = BrowserFixture::new();
        state::with_state(|s| {
            s.power = true;
            s.energy = false;
            s.voltage = false;
            s.temp = false;
            s.user_toggled = state::METRIC_KEYS.to_vec();
            s.window = 10 * MINUTE_MS;
            s.metrics = (0..20).map(sample).collect();
        });
        add_scale_chips(10 * MINUTE_MS);
        sync();
        assert!(scale_chip_active("current"));
        assert!(!scale_chip_active("other"));

        let chart_range = || {
            with_charts_ref(|charts| {
                let power = charts.get("power").expect("power chart");
                (power.xmin, power.xmax)
            })
        };
        let live_range = chart_range();
        let press = with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            let scale = power.scale();
            Press {
                id: 1,
                x: scale.plot_l + (scale.plot_r - scale.plot_l) * 0.2,
                y: scale.plot_t,
                scale,
            }
        });
        let end_x = press.scale.plot_l + (press.scale.plot_r - press.scale.plot_l) * 0.6;
        begin_selection("power", press, end_x);
        assert!(selection_active());
        assert!(scale_chip_active("current"));
        with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            assert!(!power.zoom_overlay.class_list().contains("hidden"));
        });
        finish_selection(1, true);
        assert!(!selection_active());
        assert!(!scale_chip_active("current"));
        assert!(!scale_chip_active("other"));
        with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            assert!(power.zoom_overlay.class_list().contains("hidden"));
        });
        let zoom_range = chart_range();
        assert_ne!(live_range, zoom_range);
        let frozen_ds = LAST_DS.with(|ds| ds.borrow().clone());
        let tip_x = with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            power.plot_l + (power.plot_r - power.plot_l) * 0.5
        });
        let tip_is_open = || {
            with_charts_ref(|charts| {
                let power = charts.get("power").expect("power chart");
                !power.tip.class_list().contains("hidden") && power.tip_px >= 0.0
            })
        };
        Chart::show_tip("power", tip_x, false);
        assert!(tip_is_open());

        state::push_metric(sample(10_000));
        sync();

        assert!(tip_is_open());
        assert_eq!(chart_range(), zoom_range);
        assert_eq!(LAST_DS.with(|ds| ds.borrow().clone()), frozen_ds);
        reset_zoom();
        assert!(!zoom_active());
        assert!(!tip_is_open());
        with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            assert!(power.xhair.class_list().contains("hidden"));
            assert_eq!(power.tip_px, -1.0);
        });
        assert!(scale_chip_active("current"));
        assert!(!scale_chip_active("other"));
        assert_ne!(chart_range(), live_range);
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn visibility_changes_preserve_frozen_zoom() {
        let _fixture = BrowserFixture::new();
        state::with_state(|s| {
            s.power = true;
            s.energy = false;
            s.voltage = false;
            s.temp = false;
            s.user_toggled = state::METRIC_KEYS.to_vec();
            s.window = 10 * MINUTE_MS;
            s.events = vec![event(0, ChargeStatus::Preparing)];
            s.metrics = (0..20)
                .flat_map(|t| {
                    [
                        sample(t),
                        Metrics::DpmData(DpmSelection {
                            ts: Ts(t),
                            power: Some(6_000),
                            voltage: Some(234),
                        }),
                    ]
                })
                .collect();
        });
        sync();

        let scale = with_charts_ref(|charts| charts.get("power").expect("power chart").scale());
        let from_x = scale.plot_l + (scale.plot_r - scale.plot_l) * 0.2;
        let to_x = scale.plot_l + (scale.plot_r - scale.plot_l) * 0.6;
        let range = (
            t_of_x(scale.plot_l, scale.plot_r, scale.xmin, scale.xmax, from_x),
            t_of_x(scale.plot_l, scale.plot_r, scale.xmin, scale.xmax, to_x),
        );
        let snapshot = SampleSnapshot::current();
        with_zoom(|zoom| zoom.active = Some(Zoom::new(range, snapshot)));
        render_zoom(false);

        let chart_range = || {
            with_charts_ref(|charts| {
                let power = charts.get("power").expect("power chart");
                (power.xmin, power.xmax)
            })
        };
        let canvas =
            with_charts_ref(|charts| charts.get("power").expect("power chart").canvas.clone());
        let zoom_range = chart_range();
        let snapshot = || {
            with_active_zoom_ref(|zoom| {
                (
                    zoom.snapshot.metrics.as_ptr(),
                    zoom.snapshot.metrics.len(),
                    zoom.snapshot.events.as_ptr(),
                    zoom.snapshot.events.len(),
                )
            })
            .expect("snapshot")
        };
        let frozen_snapshot = snapshot();
        let frozen_events = with_active_zoom_ref(|zoom| zoom.snapshot.events.clone())
            .expect("frozen status events");
        let original = canvas.to_data_url().expect("canvas data");

        state::push_metric(Metrics::MeterValues(MeterValueSelection {
            ts: Ts(15),
            power: Some(9_000),
            ..Default::default()
        }));
        state::push_event_local(event(15, ChargeStatus::Available));
        render_zoom(false);
        assert_eq!(canvas.to_data_url().expect("canvas data"), original);
        assert_eq!(snapshot(), frozen_snapshot);
        assert_eq!(
            with_active_zoom_ref(|zoom| zoom.snapshot.events.clone()),
            Some(frozen_events)
        );

        let items = legend_items();
        items[0].unchecked_ref::<web_sys::HtmlElement>().click();
        assert!(has_active_zoom());
        assert_eq!(chart_range(), zoom_range);
        assert_eq!(snapshot(), frozen_snapshot);
        assert!(with_charts_ref(|charts| charts
            .get("power")
            .expect("power chart")
            .hidden_series
            .contains(&MetricSource::DpmData)));
        assert_ne!(canvas.to_data_url().expect("canvas data"), original);

        items[0].unchecked_ref::<web_sys::HtmlElement>().click();
        assert_eq!(canvas.to_data_url().expect("canvas data"), original);

        state::mark_user_toggled("power");
        assert!(!state::toggle("power"));
        refresh_visibility();
        assert!(!with_charts_ref(|charts| charts.contains_key("power")));
        assert!(has_active_zoom());
        assert_eq!(with_active_zoom_ref(|zoom| zoom.range), Some(zoom_range));

        assert!(state::toggle("power"));
        refresh_visibility();
        assert!(has_active_zoom());
        assert_eq!(chart_range(), zoom_range);
        assert_eq!(snapshot(), frozen_snapshot);
        let restored =
            with_charts_ref(|charts| charts.get("power").expect("power chart").canvas.clone());
        assert_eq!(restored.to_data_url().expect("canvas data"), original);
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    fn single_sample_x_scale_keeps_symmetric_slack() {
        let _fixture = BrowserFixture::new();
        state::with_state(|s| {
            s.power = true;
            s.energy = false;
            s.voltage = false;
            s.temp = false;
            s.user_toggled = state::METRIC_KEYS.to_vec();
            s.window = DAY_MS;
            s.metrics = vec![sample(42)];
        });
        sync();
        with_charts_ref(|charts| {
            let power = charts.get("power").expect("power chart");
            assert_eq!(power.xmin, 42 - 24 * MINUTE_MS);
            assert_eq!(power.xmax, 42 + 24 * MINUTE_MS);
        });
    }
}
