#![allow (non_snake_case)]


// rendering for the bottom status bar .. the cell model/spec lives in crate::status_bar, this
// .. module only turns resolved cells into gpui elements (plain text, one color per cell)
//
// the bar reads as a left-to-right sequence of groups, with normal spacing between cells .. the
// .. separators are optional strings from the configs, and groups only decide the ordering


use std::time::Duration;

use gpui::prelude::*;
use gpui::{div, px, rgba, AnyElement, Context, SharedString, Window};

use crate::status_bar::{Align, BarSize, CellView};

use super::*;


/// the small, fixed gap between two cells .. (the only spacing knob, on purpose)
const CELL_GAP : f32 = 8.0;




/// (bar height, text size) for each of the size presets
fn size_metrics (size:BarSize) -> (f32, f32) {
    match size {
        BarSize::Small  => (20.0, 11.0),
        BarSize::Medium => (26.0, 13.0),
        BarSize::Large  => (30.0, 15.0),
    }
}




impl SwitcheApp {

    /// re-resolves the status-bar cells for the current moment, and repaints only when
    /// .. something visible actually changed (an idle bar therefore costs no repaints)
    pub(super) fn refresh_status (&mut self, cx:&mut Context<Self>) {
        if !self.status_bar.enabled { return }
        let now = crate::win_apis::get_local_time();
        let vitals = crate::metrics::capture();
        let cells = crate::status_bar::resolve (
            &self.status_bar, &now, &|key| crate::status_pipe::lookup (key), &vitals
        );
        if cells == self.status_cells { return }
        // the hovered index may no longer mean the same cell .. but a cell whose *text* merely
        // .. changed (a cpu percentage, a clock minute) is still the same cell, so the tooltip
        // .. stays up rather than being dismissed every time a number ticks
        let keep_tip = self.status_tip.is_some_and (|idx|
            match (self.status_cells.get (idx), cells.get (idx)) {
                (Some (old), Some (new)) => old.label == new.label && old.align == new.align,
                _ => false,
            }
        );
        self.status_cells = cells;
        if !keep_tip { self.status_tip = None }
        cx.notify();
    }

    /// Starts the status-bar ticker. Everything in the bar is minute-granular (there are no
    /// .. seconds), so the *repaint* side is deliberately lazy: it only resolves while the window
    /// .. is up, and only repaints when a resolved cell actually changed.
    ///
    /// The metric sampler is the one thing that ticks every second regardless, hidden or not ..
    /// .. it is a couple of syscalls (see crate::metrics), and it means opening the bar shows a
    /// .. properly filled cpu window instead of a one-second blip.
    pub(super) fn start_status_ticker (&mut self, cx:&mut Context<Self>) {
        cx.spawn (async move |this, cx| {
            loop {
                cx.background_executor() .timer (Duration::from_secs (1)) .await;
                crate::metrics::sample();
                if !ss().is_fgnd.is_set() { continue }
                if this.update (cx, |this, cx| this.refresh_status (cx)) .is_err() { break }
            }
        }) .detach();
    }

    /// re-reads the status-bar configs .. called on reload/refresh of the app
    pub(super) fn reload_status (&mut self, cx:&mut Context<Self>) {
        self.status_bar = ss().conf.get_status_bar_spec();
        // force a re-resolve so that a disabled->enabled flip (or a color change) takes effect
        self.status_cells.clear();
        self.refresh_status (cx);
    }

    /// vertical space the bar occupies in the window (0 when it's disabled)
    pub(super) fn status_height (&self) -> f32 {
        if self.status_bar.enabled { size_metrics (self.status_bar.size).0 } else { 0.0 }
    }


    /// a cell is just text (plus an optional dimmer label) .. separator cells are no different
    fn status_cell (&self, idx:usize, c:&CellView, cx:&mut Context<Self>) -> AnyElement {
        let mut cell = div().flex_none().flex().flex_row().items_center().whitespace_nowrap()
            .id (SharedString::from (format!("status-cell-{}", idx)));

        // cells that carry a tooltip report their hover state .. the tooltip itself is drawn
        // .. once, above the bar, by render_status_bar
        if c.tip.is_some() {
            cell = cell.on_hover (cx.listener (move |this, hovered:&bool, _window, cx| {
                let next = if *hovered { Some (idx) } else if this.status_tip == Some (idx) { None } else { this.status_tip };
                if this.status_tip != next { this.status_tip = next; cx.notify() }
            }));
        }

        if let Some (label) = &c.label {
            cell = cell.child (
                div().text_color (rgba (crate::status_bar::dim (c.color))) .child (label.clone())
            );
        }
        cell.child (div().text_color (rgba (c.color)) .child (c.text.clone())) .into_any_element()
    }


    /// `rule` draws the thin separator above the bar .. which only makes sense while the list
    /// .. area is actually scrollable (otherwise the bar just sits at the bottom on its own)
    pub(super) fn render_status_bar (&self, rule:bool, window:&Window, cx:&mut Context<Self>) -> AnyElement {
        let (height, font_sz) = size_metrics (self.status_bar.size);

        let mut bar = div()
            .relative().w_full().flex_none().h(px(height))
            .flex().flex_row().items_center()
            .text_size(px(font_sz));

        if rule {
            // drawn inside the bar's own top edge, so toggling it never shifts the layout
            bar = bar.child (
                div().absolute().top(px(0.)).left(px(0.)).right(px(0.)).h(px(1.)).bg(rgba(C_MENU_SEP))
            );
        }

        // cells render in config order, but the left-aligned ones come first, then a flexible
        // .. gap, then the right-aligned ones .. (that is all 'align' means, no grouping)
        let has_right = self.status_cells.iter().any (|c| c.align == Align::Right);
        let mut row : Vec <AnyElement> = Vec::with_capacity (self.status_cells.len() * 2);

        let mut first = true;
        for (i, c) in self.status_cells.iter().enumerate() {
            if c.align != Align::Left { continue }
            if !first { row.push (div().w(px(CELL_GAP)).flex_none().into_any_element()) }
            first = false;
            row.push (self.status_cell (i, c, cx))
        }
        if has_right { row.push (div().flex_1().into_any_element()) }
        let mut first = true;
        for (i, c) in self.status_cells.iter().enumerate() {
            if c.align != Align::Right { continue }
            if !first { row.push (div().w(px(CELL_GAP)).flex_none().into_any_element()) }
            first = false;
            row.push (self.status_cell (i, c, cx))
        }

        bar = bar.child (
            div().w_full().min_w(px(0.)).overflow_hidden()
                .flex().flex_row().items_center()
                .children (row)
        );

        // a cell tooltip .. centered over its cell, and kept inside the bar's width
        if let Some (idx) = self.status_tip {
            if let Some (tip) = self.status_cells.get (idx) .and_then (|c| c.tip.as_ref()) {
                let bar_w = (f32::from (window.bounds().size.width) - 2.0 * (ROOT_PAD + BORDER) - 24.0).max (1.0);
                let (cell_x, cell_w) = self.status_cell_metrics (window, idx, font_sz, bar_w);
                // pushers may send multi-line tips .. (e.g. one device per line)
                let lines : Vec <String> = tip.split ('\n') .map (|l| l.to_string()) .collect();
                let text_w = lines.iter() .map (|l| shape_text_width (window, l, 12.0)) .fold (0.0f32, f32::max);
                let tip_w = (text_w + 16.0).min (460.0);
                let left = (cell_x + cell_w / 2.0 - tip_w / 2.0) .clamp (6.0, (bar_w - tip_w - 6.0) .max (6.0));

                let tip_el = div().absolute().left(px(left)).bottom(px(height))
                    .child (tooltip_panel (tip_w, &lines));

                bar = bar.child (tip_el);
            }
        }

        bar.into_any_element()
    }


    /// the (x, width) of a rendered cell, in bar-local coordinates ..
    /// .. left-aligned cells lay out from the left edge, right-aligned ones from the right edge
    fn status_cell_metrics (&self, window:&Window, idx:usize, font_sz:f32, bar_w:f32) -> (f32, f32) {
        let widths : Vec <f32> = self.status_cells.iter()
            .map (|c| cell_text_width (window, c, font_sz))
            .collect();

        if self.status_cells [idx] .align == Align::Left {
            let mut x = 0.0;
            let mut seen = 0;
            for (i, c) in self.status_cells.iter().enumerate() {
                if c.align != Align::Left { continue }
                if seen > 0 { x += CELL_GAP }
                seen += 1;
                if i == idx { return (x, widths [idx]) }
                x += widths [i];
            }
            (x, widths [idx])
        } else {
            let mut total = 0.0;
            let mut seen = 0;
            for (i, c) in self.status_cells.iter().enumerate() {
                if c.align != Align::Right { continue }
                if seen > 0 { total += CELL_GAP }
                seen += 1;
                total += widths [i];
            }
            let mut x = bar_w - total;
            let mut seen = 0;
            for (i, c) in self.status_cells.iter().enumerate() {
                if c.align != Align::Right { continue }
                if seen > 0 { x += CELL_GAP }
                seen += 1;
                if i == idx { return (x, widths [idx]) }
                x += widths [i];
            }
            (x, widths [idx])
        }
    }
}


/// the rendered width of a cell .. (label and value are drawn with the same size)
fn cell_text_width (window:&Window, c:&CellView, font_sz:f32) -> f32 {
    let label_w = c.label.as_deref() .map (|l| shape_text_width (window, l, font_sz)) .unwrap_or (0.0);
    label_w + shape_text_width (window, &c.text, font_sz)
}


