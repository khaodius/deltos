//! A query plan as an indented tree: each node with what it does, its conditions, and
//! bars for its own share of the cost and the time, with the most expensive node marked.
//! A strip down the left of each node shows its share of the whole plan's work, and
//! nodes that take a large share are named slow. Row counts that are far from the
//! planner's estimate are pointed out. A node with steps under it folds.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, Hsla, IntoElement, SharedString, Window, div, prelude::*, px,
};

use crate::lang::plan::{Plan, PlanNode, PlanSource};
use crate::theme::Theme;
use crate::ui::icons::{Icon, icon};
use crate::ui::{Tooltip, caption, switch, thousands};

/// Lines drawn at most; a plan larger than this is cut with a note.
const MAX_LINES: usize = 2_000;

/// A measured node with at least this share of the plan's own time is called slow...
const SLOW_SHARE: f32 = 0.2;
/// ...when it also took at least this many milliseconds of its own.
const SLOW_MS: f64 = 1.0;

/// Folds or unfolds the node at a line of [`Plan::lines`].
pub type OnFold = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// The header above a plan: the totals and, where the plan can be measured, the switch
/// that runs the statement to measure it.
pub fn header(
    plan: Option<&Plan>,
    source: PlanSource,
    analyze: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    t: &Theme,
) -> AnyElement {
    let mut facts: Vec<String> = Vec::new();
    if let Some(plan) = plan {
        if let Some(ms) = plan.planning_ms {
            facts.push(format!("Planning {}", millis(ms)));
        }
        if let Some(ms) = plan.execution_ms {
            facts.push(format!("Execution {}", millis(ms)));
        }
        if let Some(cost) = plan.total_cost {
            facts.push(format!("Cost {}", number(cost)));
        }
    }
    div()
        .flex_none()
        .h(t.bar_height)
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(12.))
        .bg(t.base)
        .border_b_1()
        .border_color(t.border)
        .text_size(t.small_size)
        .child(caption("Plan", t))
        .child(div().text_color(t.text_muted).child(facts.join("  ·  ")))
        .child(div().flex_1())
        .when(source.can_analyze(), |el| {
            let label = match source {
                PlanSource::Mongo => "Execution stats",
                _ => "Analyze",
            };
            el.when(analyze, |el| {
                el.child(
                    div()
                        .text_color(t.warning)
                        .child("Runs the statement to measure it"),
                )
            })
            .child(div().text_color(t.text_muted).child(label))
            .child(
                switch("plan-analyze", analyze, t)
                    .tooltip(|_, cx| {
                        Tooltip::view("Run the statement and show real row counts and times", cx)
                    })
                    .on_click(move |_, window, cx| on_toggle(window, cx)),
            )
        })
        .into_any_element()
}

/// The tree itself, without the nodes under the lines in `folded`.
pub fn tree(plan: &Plan, folded: &HashSet<usize>, on_fold: OnFold, t: &Theme) -> AnyElement {
    let lines = plan.lines();
    if lines.is_empty() {
        return crate::ui::empty_state("The plan is empty", None, t).into_any_element();
    }
    let hottest = plan.hottest();
    let shares = plan.shares();
    let under = plan.descendants();
    let max_self_cost = plan.max_of(|n| n.self_cost);
    let max_self_time = plan.max_of(|n| n.self_time_ms);
    let show_cost = lines.iter().any(|l| l.node.cost.is_some());
    let show_rows = lines
        .iter()
        .any(|l| l.node.estimated_rows.is_some() || l.node.actual_rows.is_some());
    let show_time = lines.iter().any(|l| l.node.time_ms.is_some());
    let mut list = div()
        .id("plan-tree")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .w_full()
                .px(px(10.))
                .py(px(4.))
                .gap(px(10.))
                .border_b_1()
                .border_color(t.border)
                .text_size(t.small_size)
                .text_color(t.text_faint)
                .child(div().flex_1().child("Step"))
                .when(show_cost, |el| el.child(metric_head("Cost")))
                .when(show_rows, |el| el.child(metric_head("Rows")))
                .when(show_time, |el| el.child(metric_head("Time"))),
        );
    let mut ix = 0;
    let mut drawn = 0;
    while ix < lines.len() && drawn < MAX_LINES {
        let line = lines[ix];
        let hot = hottest == Some(ix);
        let below = under.get(ix).copied().unwrap_or(0);
        let holds_hottest = hottest.is_some_and(|h| h > ix && h <= ix + below);
        let fold = (below > 0).then(|| Fold {
            line: ix,
            folded: folded.contains(&ix),
            hidden: below,
            holds_hottest,
            on_fold: on_fold.clone(),
        });
        list = list.child(row(
            line.node,
            line.depth,
            hot,
            shares.get(ix).copied().flatten(),
            fold,
            (show_cost, show_rows, show_time),
            (max_self_cost, max_self_time),
            t,
        ));
        drawn += 1;
        ix += if folded.contains(&ix) { below + 1 } else { 1 };
    }
    if ix < lines.len() {
        list = list.child(
            div()
                .p(px(10.))
                .text_size(t.small_size)
                .text_color(t.text_faint)
                .child(format!(
                    "{} more steps are not shown.",
                    thousands((lines.len() - ix) as u64)
                )),
        );
    }
    list.into_any_element()
}

fn metric_head(label: &'static str) -> impl IntoElement {
    div()
        .w(metric_width(label == "Rows"))
        .flex_none()
        .text_right()
        .child(label)
}

/// Rows hold two counts side by side once the plan is measured.
fn metric_width(rows: bool) -> gpui::Pixels {
    px(if rows { 150. } else { 112. })
}

/// Whether the misestimate is "more" or "fewer", and how many times.
fn misestimate_label(ratio: f64) -> String {
    let (times, way) = if ratio >= 1.0 {
        (ratio, "more")
    } else {
        (1.0 / ratio, "fewer")
    };
    let times = if times >= 1000.0 {
        thousands(times.round() as u64)
    } else {
        format!("{times:.0}")
    };
    format!("{times}× {way} rows than estimated")
}

/// A node with steps under it, which folds.
struct Fold {
    line: usize,
    folded: bool,
    hidden: usize,
    /// The most expensive step is among those under it.
    holds_hottest: bool,
    on_fold: OnFold,
}

fn row(
    node: &PlanNode,
    depth: usize,
    hot: bool,
    share: Option<f32>,
    fold: Option<Fold>,
    (show_cost, show_rows, show_time): (bool, bool, bool),
    (max_cost, max_time): (f64, f64),
    t: &Theme,
) -> impl IntoElement {
    // Shares of estimated cost are shown, but only measured time makes a node slow.
    let measured = node.self_time_ms.is_some();
    let slow =
        share.is_some_and(|s| s >= SLOW_SHARE) && node.self_time_ms.is_some_and(|ms| ms >= SLOW_MS);
    let strip = if measured { t.warning } else { t.accent };
    // Measured time is a warning; estimated cost is only information.
    let title_color = if hot || slow { strip } else { t.text };
    let misestimate = node.misestimate();
    let folded = fold.as_ref().is_some_and(|f| f.folded);
    let hidden = fold.as_ref().map_or(0, |f| f.hidden);
    let hides_hottest = fold.as_ref().is_some_and(|f| f.folded && f.holds_hottest);
    let marker: AnyElement = match fold {
        Some(Fold {
            line,
            folded,
            on_fold,
            ..
        }) => div()
            .id(("plan-fold", line))
            .flex_none()
            .w(px(14.))
            .h(px(16.))
            .flex()
            .items_center()
            .text_color(t.text_muted)
            .cursor_pointer()
            .hover(|s| s.text_color(t.text))
            .child(
                icon(if folded {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                })
                .size(px(11.)),
            )
            .on_click(move |_, window, cx| on_fold(line, window, cx))
            .into_any_element(),
        None => div()
            .flex_none()
            .w(px(14.))
            .text_size(t.small_size)
            .text_color(t.text_faint)
            .child(if depth > 0 { "└" } else { "" })
            .into_any_element(),
    };
    div()
        .flex()
        .w_full()
        .items_start()
        .pr(px(10.))
        .py(px(5.))
        .gap(px(10.))
        .border_b_1()
        .border_color(t.grid_line)
        .when(hot, |el| el.bg(strip.opacity(0.07)))
        .when(slow && !hot, |el| el.bg(t.warning.opacity(0.04)))
        // The node's share of the whole plan, as a strip whose strength follows it.
        .child(
            div()
                .flex_none()
                .w(px(3.))
                .h(px(16.))
                .mr(px(7.))
                .rounded_full()
                .when_some(share, |el, s| {
                    el.bg(strip.opacity((0.12 + 0.88 * s).min(1.0)))
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_start()
                .child(div().flex_none().w(px(depth as f32 * 18.)))
                .child(marker)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(t.ui_size)
                                .font_weight(if hot {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(title_color)
                                .child(SharedString::from(node.title.clone()))
                                .when(hot, |el| {
                                    el.child(
                                        div()
                                            .px(px(5.))
                                            .rounded(t.radius_small)
                                            .bg(strip.opacity(0.15))
                                            .text_size(t.small_size)
                                            .text_color(strip)
                                            .child("most expensive"),
                                    )
                                })
                                .when(slow && !hot, |el| {
                                    el.child(
                                        div()
                                            .px(px(5.))
                                            .rounded(t.radius_small)
                                            .bg(t.warning.opacity(0.1))
                                            .text_size(t.small_size)
                                            .text_color(t.warning)
                                            .child("slow"),
                                    )
                                })
                                .when_some(share.filter(|s| *s >= 0.01), |el, s| {
                                    el.child(
                                        div()
                                            .text_size(t.small_size)
                                            .text_color(if slow { t.warning } else { t.text_faint })
                                            .child(format!("{:.0}%", s * 100.0)),
                                    )
                                })
                                .when(node.warning && !hot && !slow, |el| {
                                    el.child(
                                        div()
                                            .text_size(t.small_size)
                                            .text_color(t.text_faint)
                                            .child("·  worth a look"),
                                    )
                                }),
                        )
                        .when_some(misestimate, |el, ratio| {
                            el.child(
                                div()
                                    .text_size(t.small_size)
                                    .text_color(t.warning)
                                    .child(misestimate_label(ratio)),
                            )
                        })
                        .when(folded, |el| {
                            el.child(
                                div()
                                    .text_size(t.small_size)
                                    .text_color(t.text_faint)
                                    .child(format!(
                                        "{} {} folded{}",
                                        thousands(hidden as u64),
                                        if hidden == 1 { "step" } else { "steps" },
                                        if hides_hottest {
                                            ", the most expensive among them"
                                        } else {
                                            ""
                                        }
                                    )),
                            )
                        })
                        .children(node.details.iter().map(|d| {
                            div()
                                .w_full()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_family(t.mono_font.clone())
                                .text_size(t.small_size)
                                .text_color(t.text_faint)
                                .child(SharedString::from(d.clone()))
                        })),
                ),
        )
        .when(show_cost, |el| {
            el.child(metric(
                node.cost.map(number),
                node.self_cost.map(|c| fraction(c, max_cost)),
                hot.then_some(strip),
                t,
            ))
        })
        .when(show_rows, |el| {
            let off = misestimate.is_some();
            let text = match (node.estimated_rows, node.actual_rows) {
                (Some(e), Some(a)) => Some(format!("{} → {}", count(e), count(a))),
                (Some(e), None) => Some(count(e)),
                (None, Some(a)) => Some(count(a)),
                (None, None) => None,
            };
            el.child(
                metric(text, None, hot.then_some(strip), t)
                    .w(metric_width(true))
                    .when(off, |m| m.text_color(t.warning)),
            )
        })
        .when(show_time, |el| {
            el.child(metric(
                node.time_ms.map(millis),
                node.self_time_ms.map(|v| fraction(v, max_time)),
                hot.then_some(strip),
                t,
            ))
        })
}

/// A number with a bar under it for its share of the largest.
/// `hot` is the bar's color for the most expensive node.
fn metric(text: Option<String>, share: Option<f32>, hot: Option<Hsla>, t: &Theme) -> gpui::Div {
    div()
        .w(metric_width(false))
        .flex_none()
        .whitespace_nowrap()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(3.))
        .text_size(t.small_size)
        .text_color(t.text_muted)
        .child(text.unwrap_or_default())
        .children(share.map(|share| {
            div()
                .w(px(80.))
                .h(px(3.))
                .rounded_full()
                .bg(t.border)
                .child(
                    div()
                        .h_full()
                        .w(px(80. * share))
                        .rounded_full()
                        .bg(hot.unwrap_or(t.accent)),
                )
        }))
}

fn fraction(value: f64, max: f64) -> f32 {
    if max > 0.0 {
        (value / max).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}

fn millis(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

fn number(v: f64) -> String {
    if v >= 1000.0 {
        thousands(v.round() as u64)
    } else {
        format!("{v:.2}")
    }
}

fn count(v: f64) -> String {
    thousands(v.max(0.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misestimates_read_both_ways() {
        assert_eq!(misestimate_label(100.0), "100× more rows than estimated");
        assert_eq!(misestimate_label(0.02), "50× fewer rows than estimated");
        assert_eq!(
            misestimate_label(12_345.0),
            "12,345× more rows than estimated"
        );
    }
}
