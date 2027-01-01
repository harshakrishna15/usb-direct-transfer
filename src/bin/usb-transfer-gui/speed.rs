//! Measure transfer throughput at the worker's sample times, independently
//! of how often the window repaints or how many events arrive together.
use super::{
    Progress, RATE_STALE_AFTER,
    appearance::{Icon, bar_color, emphasis, icon},
    progress::duration_label,
    size,
};
use eframe::egui::{self, Align2, RichText, Stroke, TextStyle, Ui, pos2, vec2};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_millis(300);

struct Sample {
    end: Instant,
    rate: f64,
}

pub(super) struct History {
    started: Instant,
    initial: u64,
    // Start of the next measurement interval. A resumed prefix is part of
    // overall progress but must never contribute to measured throughput.
    anchor: (Instant, u64),
    points: VecDeque<Sample>,
    peak: f64,
}

impl History {
    pub(super) fn new(started: Instant, initial: u64) -> Self {
        Self {
            started,
            initial,
            anchor: (started, initial),
            points: VecDeque::new(),
            peak: 0.,
        }
    }

    pub(super) fn record(&mut self, end: Instant, done: u64) {
        let elapsed = end.duration_since(self.anchor.0);
        if elapsed < INTERVAL {
            return;
        }
        let rate = done.saturating_sub(self.anchor.1) as f64 / elapsed.as_secs_f64();
        self.anchor = (end, done);
        self.peak = self.peak.max(rate);
        self.points.push_back(Sample { end, rate });
        // Keep one sample just before the left edge to draw a continuous line.
        while self
            .points
            .get(1)
            .is_some_and(|p| end.duration_since(p.end) >= WINDOW)
        {
            self.points.pop_front();
        }
    }

    pub(super) fn current(&self, now: Instant) -> Option<f64> {
        let last = self.points.back()?;
        (last.rate > 0. && now.duration_since(last.end) < RATE_STALE_AFTER).then_some(last.rate)
    }

    fn elapsed(&self, now: Instant) -> Duration {
        now.duration_since(self.started)
    }

    fn average(&self, now: Instant, done: u64) -> Option<f64> {
        let elapsed = self.elapsed(now);
        (elapsed >= INTERVAL)
            .then(|| done.saturating_sub(self.initial) as f64 / elapsed.as_secs_f64())
    }

    fn graph(&self, ui: &mut Ui, now: Instant, height: f32) {
        let (area, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), egui::Sense::hover());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Transfer speed history")
        });
        let painter = ui.painter_at(area);
        let labelled = height >= 95.;
        let plot = area.with_max_y(area.bottom() - if labelled { 21. } else { 0. });
        graph_grid(ui, &painter, plot, labelled);
        let rect = plot.shrink(3.);
        let elapsed = self.elapsed(now);
        let start = self.started + elapsed.saturating_sub(WINDOW);
        let caption = |pos, align: Align2, text: String| {
            let color = ui.visuals().weak_text_color();
            let galley = painter.layout_no_wrap(text, TextStyle::Small.resolve(ui.style()), color);
            let bounds = align.anchor_size(pos, galley.size());
            if plot.contains(pos) {
                painter.rect_filled(bounds.expand2(vec2(2., 0.)), 1., ui.visuals().window_fill);
            }
            painter.galley(bounds.min, galley, color);
        };
        let Some(first) = self.points.front() else {
            caption(
                plot.center(),
                Align2::CENTER_CENTER,
                "Measuring speed…".into(),
            );
            return;
        };
        if labelled {
            // Distinguish the two ends of the 30-second window even after an hour.
            let time = |duration: Duration| {
                let seconds = duration.as_secs();
                if seconds >= 3600 {
                    format!("{} {}s", duration_label(seconds), seconds % 60)
                } else if seconds == 0 && !duration.is_zero() {
                    format!("{:.1}s", duration.as_secs_f32())
                } else {
                    duration_label(seconds)
                }
            };
            caption(
                area.left_bottom(),
                Align2::LEFT_BOTTOM,
                time(self.elapsed(start)),
            );
            caption(
                area.right_bottom(),
                Align2::RIGHT_BOTTOM,
                format!("{} elapsed", time(elapsed)),
            );
        }
        let span = now.duration_since(start).as_secs_f32().max(f32::EPSILON);
        let top = self
            .points
            .iter()
            .filter(|point| point.end >= start)
            .map(|point| point.rate)
            .fold(0., f64::max);
        // Round up in binary steps so small speed fluctuations don't rescale
        // the grid. Leave the top row clear for the scale.
        let scale = if labelled && top > 0. {
            let step = 2_f64.powf(top.log2().floor() - 2.).max(1.);
            (top * 4. / 3. / step).ceil() * step
        } else {
            top.max(1.) * 1.1
        };
        let position = |at: Instant, rate: f64| {
            let x = (at.duration_since(start).as_secs_f32() / span).min(1.);
            let y = (rate / scale).min(1.) as f32;
            pos2(
                rect.left() + x * rect.width(),
                rect.bottom() - y * rect.height(),
            )
        };

        let mut line = Vec::with_capacity(self.points.len() + 3);
        let initial = if start.duration_since(first.end) < RATE_STALE_AFTER {
            first.rate
        } else {
            0.
        };
        line.push(position(start, initial));
        let mut previous = start;
        for point in &self.points {
            if point.end < start {
                continue;
            }
            if point.end.duration_since(previous) > RATE_STALE_AFTER {
                line.push(position(previous, 0.));
                line.push(position(point.end, 0.));
            }
            line.push(position(point.end, point.rate));
            previous = point.end;
        }
        if now.duration_since(self.anchor.0) >= RATE_STALE_AFTER {
            line.push(position(previous, 0.));
            line.push(position(now, 0.));
        } else if previous < now
            && let Some(last) = self.points.back()
        {
            line.push(position(now, last.rate));
        }
        paint_curve(ui, &painter, line, rect.bottom());
        if labelled && top > 0. {
            caption(
                rect.left_top() + vec2(3., 0.),
                Align2::LEFT_TOP,
                format!("0–{}/s", size(scale as u64)),
            );
        }
        if let Some(cursor) = response.hover_pos()
            && plot.contains(cursor)
            && let Some(point) = self
                .points
                .iter()
                .filter(|point| point.end >= start)
                .min_by(|a, b| {
                    let distance = |p: &Sample| (position(p.end, p.rate).x - cursor.x).abs();
                    distance(a).total_cmp(&distance(b))
                })
        {
            let pos = position(point.end, point.rate);
            painter.vline(
                pos.x,
                rect.y_range(),
                Stroke::new(1_f32, ui.visuals().weak_text_color()),
            );
            painter.circle_filled(pos, 3., ui.visuals().text_color());
            response.on_hover_text(format!(
                "{}/s  ·  {:.1}s elapsed",
                size(point.rate as u64),
                self.elapsed(point.end).as_secs_f32()
            ));
        }
    }
}

fn graph_grid(ui: &Ui, painter: &egui::Painter, plot: egui::Rect, labelled: bool) {
    let grid = Stroke::new(
        1_f32,
        ui.visuals()
            .panel_fill
            .lerp_to_gamma(ui.visuals().text_color(), 0.18),
    );
    painter.rect_filled(plot, 3., ui.visuals().window_fill);
    let columns = (plot.width() / 48.).round().clamp(4., 16.) as usize;
    for n in 1..columns {
        let x = plot.left() + n as f32 * plot.width() / columns as f32;
        painter.vline(x, plot.y_range(), grid);
    }
    let rows = if labelled { 4 } else { 2 };
    for n in 1..rows {
        let y = plot.top() + n as f32 * plot.height() / rows as f32;
        painter.hline(plot.x_range(), y, grid);
    }
    painter.rect_stroke(plot, 3., grid, egui::StrokeKind::Inside);
}

fn paint_curve(ui: &Ui, painter: &egui::Painter, line: Vec<egui::Pos2>, baseline: f32) {
    let color = bar_color(ui);
    let mut fill = egui::Mesh::default();
    for (i, point) in line.iter().enumerate() {
        fill.colored_vertex(*point, color.gamma_multiply(0.42));
        fill.colored_vertex(pos2(point.x, baseline), color.gamma_multiply(0.10));
        if i > 0 {
            let j = (2 * i) as u32;
            fill.add_triangle(j - 2, j - 1, j);
            fill.add_triangle(j, j - 1, j + 1);
        }
    }
    painter.add(fill);
    let end = *line.last().unwrap();
    let stroke = ui.visuals().hyperlink_color;
    painter.add(egui::Shape::line(line, Stroke::new(2.2_f32, stroke)));
    painter.circle_filled(end, 3., stroke);
}

/// A receipt freezes the last graph at the final worker timestamp.
pub(super) struct Finished {
    history: History,
    end: Instant,
    average: f64,
}

impl Finished {
    pub(super) fn summary(&self) -> String {
        let seconds = self.history.elapsed(self.end).as_secs_f32();
        format!("{seconds:.1}s  ·  Avg {}/s", size(self.average as u64))
    }

    pub(super) fn show(&self, ui: &mut Ui, height: f32) {
        let label = format!(
            "{}  ·  Peak {}/s",
            self.summary(),
            size(self.history.peak as u64)
        );
        egui::Sides::new().height(height).shrink_left().show(
            ui,
            |ui| {
                if ui.available_width() >= 50. {
                    self.history.graph(ui, self.end, height - 4.);
                }
            },
            |ui| {
                ui.small(label);
            },
        );
    }
}

impl Progress {
    pub(super) fn finish(self) -> Option<Finished> {
        let average = self.history.average(self.sampled_at, self.done)?;
        (average > 0.).then_some(Finished {
            history: self.history,
            end: self.sampled_at,
            average,
        })
    }

    pub(super) fn speed_ui(&self, ui: &mut Ui, now: Instant, height: f32) {
        let rate = |value: f64| format!("{}/s", size(value as u64));
        let current = self.rate(now).map_or_else(|| "—".into(), rate);
        let current = emphasis(current).color(ui.visuals().hyperlink_color);
        if height < 65. {
            // A window manager can keep a tiled window at its collapsed size.
            let height = height.max(26.);
            egui::Sides::new().height(height).shrink_right().show(
                ui,
                |ui| {
                    ui.label("Speed");
                    ui.label(current);
                },
                |ui| self.history.graph(ui, now, height),
            );
            return;
        }
        let average = self.history.average(self.sampled_at, self.done);
        let compact = ui.available_width() < 465.;
        let header = 26.;
        egui::Sides::new()
            .height(header)
            .shrink_right()
            .truncate()
            .show(
                ui,
                |ui| {
                    if !compact {
                        let glyph = if self.receiving {
                            Icon::Tray
                        } else {
                            Icon::Upload
                        };
                        icon(ui, glyph, 16., ui.visuals().hyperlink_color);
                    }
                    ui.label("Speed");
                    ui.label(current);
                },
                |ui| {
                    if let Some(average) = average.filter(|_| self.history.peak > 0.) {
                        let avg = rate(average);
                        let peak = rate(self.history.peak);
                        let label = if ui.available_width() < 215. {
                            format!("Avg {avg}")
                        } else if compact {
                            format!("Avg {avg}    Peak {peak}")
                        } else {
                            format!("Average {avg}     Peak {peak}")
                        };
                        ui.label(RichText::new(label).small().weak())
                            .on_hover_text(format!("Average {avg} · Peak {peak}"));
                    }
                },
            );
        ui.add_space(3.);
        self.history.graph(ui, now, (height - header - 3.).max(32.));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_speed_has_a_visible_line_inside_a_two_axis_grid() {
        let start = Instant::now();
        let mut history = History::new(start, 0);
        for i in 1..=4 {
            history.record(start + Duration::from_secs(i), i << 20);
        }
        let ctx = egui::Context::default();
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(400.);
                history.graph(ui, start + Duration::from_secs(4), 120.);
            });
        });
        let (mut horizontal, mut vertical, mut curve) = (0, 0, false);
        for shape in output.shapes {
            match shape.shape {
                egui::Shape::LineSegment { points: [a, b], .. } if a.y == b.y => horizontal += 1,
                egui::Shape::LineSegment { points: [a, b], .. } if a.x == b.x => vertical += 1,
                egui::Shape::Path(path) if path.points.len() >= 4 => {
                    let first = path.points[0];
                    assert!(first.y > shape.clip_rect.top() + 5.);
                    assert!(path.points.iter().all(|p| p.y == first.y));
                    assert!(path.points.last().unwrap().x - first.x > 380.);
                    curve = true;
                }
                _ => {}
            }
        }
        assert!(horizontal >= 3 && vertical >= 4 && curve);
    }

    #[test]
    fn history_uses_worker_intervals_and_separates_peak_average_and_current() {
        let start = Instant::now();
        let mut h = History::new(start, 1000);
        h.record(start + Duration::from_millis(150), 1050);
        assert!(h.points.is_empty());
        h.record(start + Duration::from_millis(500), 1200);
        let now = start + Duration::from_millis(1500);
        h.record(now, 1300);
        assert_eq!(h.current(now), Some(100.));
        assert_eq!(h.average(now, 1300), Some(200.));
        assert_eq!(h.peak, 400.);
        assert_eq!(h.current(now + RATE_STALE_AFTER), None);
    }

    #[test]
    fn rolling_graph_is_bounded_and_keeps_the_full_transfer_peak() {
        let start = Instant::now();
        let mut h = History::new(start, 0);
        for i in 1..=1000 {
            h.record(start + INTERVAL * i, 3000 + u64::from(i) * 30);
        }
        assert_eq!(h.points.len(), 101);
        let end = start + INTERVAL * 1000;
        assert_eq!(end.duration_since(h.points.front().unwrap().end), WINDOW);
        assert_eq!(h.peak, 10100.);
        assert_eq!(h.current(end), Some(100.));
        assert_eq!(h.average(end, 33000), Some(110.));
    }

    #[test]
    fn no_fabricated_rate_for_already_complete_or_instant_transfers() {
        let start = Instant::now();
        let mut progress = Progress::new(false, None, start, 1024, 1024);
        progress.sample(start + INTERVAL, 1024, 1024, None);
        assert!(progress.finish().is_none());
        let mut instant = Progress::new(false, None, start, 0, 512);
        instant.sample(start, 512, 512, None);
        assert!(instant.finish().is_none());
    }
}
