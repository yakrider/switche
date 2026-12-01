use gpui::Context;

use crate::app_window;
use crate::switche::UiRequest;

use super::*;


impl SwitcheApp {
    pub(super) fn take_fresh (&mut self) -> bool {
        let fresh = self.fresh_show;
        self.fresh_show = false;
        fresh
    }
    pub(super) fn handle_invoke (&mut self) {
        if self.take_fresh() { self.reset_focus(); } else { self.focus_next(); }
    }


    // ---------------- actions ----------------

    pub(super) fn do_escape (&mut self) {
        self.fresh_show = true;
        self.scroll_armed = false; self.menu_open = false;
        self.reset_armed = false;
        self.exit_search (false);
        ss().handle_request (UiRequest::Escape);
    }
    pub(super) fn do_quit (&mut self, cx:&mut Context<Self>) {
        app_window::persist_self_window_dimensions_now (ss());
        cx.quit();
    }
    pub(super) fn do_restart (&mut self) {
        // same path the tray's restart takes: persist dims, relaunch, exit this process
        app_window::restart_app (ss());
    }
    pub(super) fn activate_cur (&mut self) {
        self.fresh_show = true;
        self.scroll_armed = false; self.menu_open = false;
        self.reset_armed = false;
        if let Some (id) = self.cur_elem {
            ss().handle_request (UiRequest::WindowActivate (id.hwnd));
        }
    }
    pub(super) fn close_cur (&mut self) {
        if let Some (id) = self.cur_elem {
            if let Some (next) = self.pick_next_elem (false, false, true) { self.set_cur (Some (next)) }
            ss().handle_request (UiRequest::WindowClose (id.hwnd));
        }
    }
    pub(super) fn peek_cur (&mut self) {
        if let Some (id) = self.cur_elem { ss().handle_request (UiRequest::WindowPeek (id.hwnd)) }
    }
    pub(super) fn handle_refresh (&mut self, cx:&mut Context<Self>) {
        self.blip_armed_indicator (cx);
        ss().handle_request (UiRequest::Refresh);
    }
    pub(super) fn handle_reload (&mut self, cx:&mut Context<Self>) {
        self.blip_armed_indicator (cx);
        self.in_search = false;
        self.scroll_armed = false; self.menu_open = false;
        self.reset_armed = false;
        self.search_text.clear();
        self.prior_search_text.clear();
        self.match_count = 0;
        self.cur_elem = None;
        self.scroll_offset = 0.0;
        self.hover_anchor = None;
        self.hovered_row = None;
        ss().handle_request (UiRequest::Reload);
        cx.notify();
    }
    pub(super) fn toggle_group_mode (&mut self) {
        let enabled = !ss().conf.check_flag__group_mode_enabled();
        ss().handle_request (UiRequest::SetGroupMode (enabled));
        self.rebuild_render_state();
        self.resync_focus_after_rebuild();
    }
    pub(super) fn toggle_auto_hide (&mut self) {
        let enabled = !ss().conf.check_flag__auto_hide_enabled();
        ss().handle_request (UiRequest::SetAutoHide (enabled));
    }

    pub(super) fn arm_reset_config (&mut self, cx:&mut Context<Self>) {
        // first step of the two-step config-reset flow, just arm it and update text
        self.reset_armed = true;
        self.reset_arm_id = self.reset_arm_id.wrapping_add (1);
        let arm_id = self.reset_arm_id;
        cx.notify();
        let (tx, rx) = async_channel::bounded (1);
        std::thread::spawn ( move || {
            std::thread::sleep (RESET_ARM_HOLD);
            let _ = tx.send_blocking (());
        } );
        cx.spawn (async move |this, cx| {
            let _ = rx.recv().await;
            let _ = this.update (cx, |this, cx| {
                if this.reset_armed && this.reset_arm_id == arm_id {
                    this.reset_armed = false;
                    cx.notify();
                }
            });
        }) .detach();
    }
    fn handle_reset_config (&mut self, cx:&mut Context<Self>) {
        // config reset is two-step .. first arms and glows red, only the second actually triggers reset
        if !self.reset_armed {
            self.arm_reset_config (cx);
            return
        }
        self.reset_armed = false;
        self.reset_arm_id = self.reset_arm_id.wrapping_add (1);
        self.menu_open = false;
        self.blip_armed_indicator (cx);
        ss().handle_request (UiRequest::ResetConfig);
        cx.notify();
    }

    pub(super) fn do_menu_action (&mut self, action:MenuAction, cx:&mut Context<Self>) {
        // "reset config" is the only two-step item .. hence the special treatment
        if !matches! (action, MenuAction::ResetConfig) {
            self.menu_open = false;
            self.reset_armed = false;
            // menu actions blink the armed indicator as feedback
            self.blip_armed_indicator (cx);
        }
        match action {
            MenuAction::Refresh        => self.handle_refresh (cx),
            MenuAction::Reload         => self.handle_reload (cx),
            MenuAction::GroupToggle    => self.toggle_group_mode(),
            MenuAction::AutoHideToggle => self.toggle_auto_hide(),
            MenuAction::OpenLog        => { ss().handle_request (UiRequest::OpenLog) }
            MenuAction::EditConfig     => { ss().handle_request (UiRequest::EditConfig) }
            MenuAction::ResetConfig    => self.handle_reset_config (cx),
            MenuAction::Restart        => self.do_restart(),
            MenuAction::Quit           => self.do_quit (cx),
        }
        cx.notify();
    }

}
