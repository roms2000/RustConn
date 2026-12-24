//! The main window's header bar and tab bar while the window is fullscreen
//! (issue #354), and the header bar of a detached session window.
//!
//! Fullscreen hides the window's chrome — the header bar and, since the
//! follow-up on the same issue, the tab bar under it — so an embedded RDP or VNC
//! session is not cut by fixed strips of application controls. Both rows live
//! in one [`gtk4::Revealer`], the first top bar of the main
//! [`adw::ToolbarView`]; entering fullscreen moves the tab bar into that
//! revealer under the header, and leaving it puts the tab bar back above the
//! tab view. The two rows therefore always appear and disappear together, as
//! one block, which is what GNOME Web does with its fullscreen tab bar.
//!
//! The banners stacked under the chrome in the same toolbar view stay where they
//! are, because two of them must never be missed — the group broadcast banner
//! (#329: keystrokes are reaching tabs the user cannot see) and the hardware-key
//! touch cue (#350: without it an unlock looks hung). That is why this hides its
//! own revealer rather than calling `set_reveal_top_bars(false)`, which takes
//! every top bar with it.
//!
//! The chrome comes back without leaving fullscreen in three ways:
//!
//! - the pointer touching the top edge of the screen, the pattern GNOME apps use
//!   for a fullscreen header; it slides away again a moment after the pointer
//!   moves below it, unless it is in use (see [`State::in_use`]);
//! - F10, the primary-menu key, which would otherwise have no visible button to
//!   open. It is left alone while keyboard passthrough has cleared the menu
//!   button's `primary` flag, so the key still reaches the remote session;
//! - switching tabs, which shows it briefly so a keyboard switch is not made
//!   blind.
//!
//! While fullscreen the content extends under the top bars, so revealing the
//! chrome overlays the session instead of shrinking it. An embedded RDP session
//! resizes the remote desktop on every allocation change, and chrome that
//! reflowed the content would trigger one on every hover. For the same reason
//! the tab bar is moved in and out of the chrome only when fullscreen changes —
//! that is one resize, which entering fullscreen causes anyway.
//!
//! Touch has no hover, so on a touch screen without a keyboard the top-edge
//! reveal does not fire and F11 remains the way out of fullscreen.
//!
//! While fullscreen the header also carries Minimize and Leave Fullscreen
//! buttons, the counterparts of those on Remote Desktop Connection's connection
//! bar. The native window controls follow the desktop's button layout, which on
//! GNOME is Close alone, so Minimize is added where that layout has none; and
//! leaving must not depend on F11, which keyboard passthrough sends to the
//! session.
//!
//! The sidebar has a header bar of its own, which this revealer does not hold,
//! so entering fullscreen hides the sidebar too and leaving it brings the
//! sidebar back only if it was shown before. Meanwhile the header's sidebar
//! button and F9 still show it, laid over the session instead of beside it, for
//! the same reason the chrome overlays it; it closes on a click beside it, on
//! Escape and when a tab is selected.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk4::{gdk, glib};
use libadwaita as adw;

use crate::embedded_toolbar_overflow::contains_active_menu;
use crate::i18n::i18n;
use crate::terminal::TerminalNotebook;

/// How close to the top edge, in logical pixels, the pointer has to come to
/// reveal the chrome. Small on purpose: the top rows of a remote desktop are
/// real targets (its own title bars, a browser's tab strip), and a wide hot zone
/// would cover them with the chrome every time the user aimed there.
const REVEAL_EDGE_PX: f64 = 2.0;

/// How long the chrome waits, once the pointer has moved below it, before it
/// slides away. With two rows it is easy to overshoot the bottom one by a few
/// pixels on the way to a tab; this lets the pointer come back without the
/// target vanishing under it.
const HIDE_DELAY: Duration = Duration::from_millis(300);

/// How long the chrome stays up after a tab switch with the pointer elsewhere —
/// long enough to read which tab is now selected.
const TAB_SWITCH_LINGER: Duration = Duration::from_millis(1500);

/// The slide duration, in milliseconds. Matches the floating session toolbar,
/// so the window's two kinds of revealed controls move at the same speed.
const SLIDE_MS: u32 = 150;

/// Adds the Leave Fullscreen and Minimize buttons to a header bar, shown only
/// while `window` is fullscreen — and Minimize only where the desktop's own
/// window controls have none, as on a stock GNOME desktop.
pub fn add_window_buttons(header_bar: &adw::HeaderBar, window: &adw::ApplicationWindow) {
    let add = |icon: &str, label: &str, action: &str, wanted: fn() -> bool| {
        let button = gtk4::Button::from_icon_name(icon);
        button.set_action_name(Some(action));
        button.set_tooltip_text(Some(label));
        button.update_property(&[gtk4::accessible::Property::Label(label)]);
        window
            .bind_property("fullscreened", &button, "visible")
            .transform_to(move |_, fullscreen: bool| Some(fullscreen && wanted()))
            .sync_create()
            .build();
        header_bar.pack_end(&button);
    };

    // The action is the one F11 runs.
    add(
        "window-restore-symbolic",
        &i18n("Leave Fullscreen"),
        "win.toggle-fullscreen",
        || true,
    );
    // GTK's own action, the one behind the native button.
    add(
        "window-minimize-symbolic",
        &i18n("Minimize"),
        "window.minimize",
        || {
            // macOS does not minimize a window that is in fullscreen.
            cfg!(not(target_os = "macos"))
                && !gtk4::Settings::default()
                    .and_then(|settings| settings.gtk_decoration_layout())
                    .is_some_and(|layout| layout_has_minimize(&layout))
        },
    );
}

/// Whether a `gtk-decoration-layout` string such as
/// `appmenu:minimize,maximize,close` has a minimize button.
fn layout_has_minimize(layout: &str) -> bool {
    layout
        .split([':', ','])
        .any(|item| item.trim() == "minimize")
}

/// The block of window chrome that fullscreen hides: the header bar, and in
/// the main window's fullscreen the tab bar under it.
pub struct Chrome {
    revealer: gtk4::Revealer,
    rows: gtk4::Box,
}

impl Chrome {
    /// Wraps `header_bar` in the revealer that is added to the toolbar view as
    /// its first top bar.
    ///
    /// Wrapping does not change the header's look: libadwaita styles a header
    /// bar or a tab bar anywhere inside a toolbar view's top bar, not only as its
    /// direct child.
    pub fn new(header_bar: &adw::HeaderBar, window: &adw::ApplicationWindow) -> Self {
        let rows = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        rows.append(header_bar);

        add_window_buttons(header_bar, window);

        // Slide rather than crossfade: a crossfading revealer keeps its full
        // height while hidden, which would leave an empty raised strip — and an
        // input-swallowing one — across the top of the session. The slide moves
        // only the top bars; the content extends under them in fullscreen, so
        // its allocation does not change during the animation.
        let revealer = gtk4::Revealer::new();
        revealer.set_transition_type(gtk4::RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(SLIDE_MS);
        revealer.set_reveal_child(true);
        revealer.set_child(Some(&rows));

        Self { revealer, rows }
    }

    /// The widget to add as the toolbar view's top bar.
    pub fn widget(&self) -> &gtk4::Revealer {
        &self.revealer
    }
}

/// Wires the fullscreen chrome behaviour onto the main window.
///
/// Reacts to the window's `fullscreened` property rather than to the menu
/// action, so every path into fullscreen is covered — `win.toggle-fullscreen`,
/// F11 and a window-manager fullscreen alike. The current state is applied once
/// here as well, in case the window is already fullscreen.
pub(super) fn install(
    window: &adw::ApplicationWindow,
    toolbar_view: &adw::ToolbarView,
    split_view: &adw::OverlaySplitView,
    chrome: Chrome,
    menu_button: &gtk4::MenuButton,
    notebook: &TerminalNotebook,
) {
    let panels = MainPanels {
        split_view: split_view.downgrade(),
        sidebar_before_fullscreen: Cell::new(None),
        tab_bar: notebook.tab_bar().clone(),
        tab_bar_home: notebook.widget().clone(),
    };
    let state = install_chrome(window, toolbar_view, chrome, menu_button, Some(panels));

    // A breakpoint that starts or stops applying resets `collapsed`, and the
    // window gets its fullscreen size only after `fullscreened` changed.
    {
        let state = Rc::clone(&state);
        window.connect_current_breakpoint_notify(move |_| state.sync_sidebar());
    }

    // Opening the sidebar over the session takes the keyboard along, so its rows
    // can be reached and Escape closes it instead of going to the session;
    // closing it gives the keyboard back.
    {
        let state = Rc::clone(&state);
        let focus_before = glib::WeakRef::<gtk4::Widget>::new();
        split_view.connect_show_sidebar_notify(move |split_view| {
            let Some(window) = state.window.upgrade() else {
                return;
            };
            if !window.is_fullscreen() {
                return;
            }
            let focus = GtkWindowExt::focus(&window);
            let in_sidebar = split_view
                .sidebar()
                .zip(focus.as_ref())
                .is_some_and(|(sidebar, focus)| focus.is_ancestor(&sidebar));
            if split_view.shows_sidebar() {
                if !in_sidebar {
                    focus_before.set(focus.as_ref());
                    let _ = WidgetExt::activate_action(&window, "win.focus-sidebar", None);
                }
            } else if (in_sidebar || focus.is_none())
                && let Some(before) = focus_before.upgrade()
                && before.is_mapped()
            {
                before.grab_focus();
            }
        });
    }

    // The tab context menu is the tab view's own popover, not a menu button,
    // so `contains_active_menu` cannot see it. The view announces it instead:
    // `setup-menu` carries the page when the menu opens and `None` once it has
    // closed.
    {
        let state = Rc::clone(&state);
        notebook.tab_view().connect_setup_menu(move |_, page| {
            state.tab_menu_open.set(page.is_some());
            if page.is_none() {
                state.hide_soon_if_pointer_below();
            }
        });
    }

    // A tab switch shows the chrome for a moment. Switching from the keyboard
    // in fullscreen would otherwise give no sign of which tab is now selected.
    // The sidebar goes away with it: a session was picked, so show it.
    notebook.tab_view().connect_selected_page_notify(move |_| {
        if state.is_fullscreen() {
            state.hide_overlaid_sidebar();
            state.show(true);
            state.schedule_hide(TAB_SWITCH_LINGER);
        }
    });
}

/// Wires the fullscreen chrome behaviour onto a detached session window, which
/// has a header bar but neither a tab bar nor a sidebar.
pub fn install_detached(
    window: &adw::ApplicationWindow,
    toolbar_view: &adw::ToolbarView,
    chrome: Chrome,
    menu_button: &gtk4::MenuButton,
) {
    install_chrome(window, toolbar_view, chrome, menu_button, None);
}

/// The part both kinds of window share: hide the chrome in fullscreen, bring it
/// back on a top-edge hover and on F10.
fn install_chrome(
    window: &adw::ApplicationWindow,
    toolbar_view: &adw::ToolbarView,
    chrome: Chrome,
    menu_button: &gtk4::MenuButton,
    panels: Option<MainPanels>,
) -> Rc<State> {
    // Observes drags over the window without taking part in them; see
    // `State::in_use`.
    let drop_motion = gtk4::DropControllerMotion::new();
    window.add_controller(drop_motion.clone());

    let state = Rc::new(State {
        window: window.downgrade(),
        toolbar_view: toolbar_view.clone(),
        panels,
        revealer: chrome.revealer,
        rows: chrome.rows,
        drop_motion,
        // Starts "far below the top bars", so chrome opened with F10 before the
        // pointer has moved hides when its menu closes instead of staying up
        // indefinitely.
        last_pointer_y: Cell::new(f64::INFINITY),
        tab_menu_open: Cell::new(false),
        hide_timer: RefCell::new(None),
    });

    state.apply_fullscreen(window.is_fullscreen());
    {
        let state = Rc::clone(&state);
        window.connect_fullscreened_notify(move |win| {
            state.apply_fullscreen(win.is_fullscreen());
        });
    }

    // Capture phase: the session widgets underneath (VTE, the RDP/VNC drawing
    // area) consume pointer events in the bubble phase. A motion controller
    // never claims anything, so watching here does not take events from them.
    let motion = gtk4::EventControllerMotion::new();
    motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let state = Rc::clone(&state);
        motion.connect_motion(move |_, _x, y| {
            state.last_pointer_y.set(y);
            if !state.is_fullscreen() {
                return;
            }
            if y <= REVEAL_EDGE_PX {
                state.show(true);
            } else if state.pointer_below() {
                if state.revealer.reveals_child() {
                    state.schedule_hide_if_idle();
                }
            } else {
                state.cancel_hide();
            }
        });
    }
    {
        // Leaving the window — onto a monitor above, say — sends no further
        // motion, so the last height would stay at the top edge and keep the
        // chrome up. Count the pointer as below it instead, like a fresh start.
        // An open menu is a surface of its own, so moving into it is a leave
        // too; `in_use` keeps the chrome up meanwhile, and `enter` restores
        // the real height when the pointer comes back.
        let state = Rc::clone(&state);
        motion.connect_leave(move |_| {
            state.last_pointer_y.set(f64::INFINITY);
            if state.is_fullscreen() && state.revealer.reveals_child() {
                state.schedule_hide_if_idle();
            }
        });
    }
    {
        let state = Rc::clone(&state);
        motion.connect_enter(move |_, _x, y| state.last_pointer_y.set(y));
    }
    window.add_controller(motion);

    // F10 with the chrome hidden: show it at once and let the key carry on to
    // GTK's own primary-menu binding, which only finds a menu button that is
    // mapped. A sliding reveal maps its child on the first animation frame, too
    // late for the binding that runs right after this handler.
    let keys = gtk4::EventControllerKey::new();
    keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let state = Rc::clone(&state);
        let menu_button = menu_button.clone();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let unmodified = (modifiers & gtk4::accelerator_get_default_mod_mask()).is_empty();
            if key == gdk::Key::F10
                && unmodified
                && menu_button.is_primary()
                && state.is_fullscreen()
            {
                state.show(false);
            }
            glib::Propagation::Proceed
        });
    }
    window.add_controller(keys);

    // Chrome opened for its menu goes away again when the menu closes, unless
    // the pointer is still up in the top bars. Weak: the state holds the rows,
    // which hold this button.
    {
        let state = Rc::downgrade(&state);
        menu_button.connect_active_notify(move |button| {
            if !button.is_active()
                && let Some(state) = state.upgrade()
            {
                state.hide_soon_if_pointer_below();
            }
        });
    }

    state
}

/// What only the main window has: the sidebar and the tab bar.
struct MainPanels {
    /// The window's split view; weak, it is the window's own descendant.
    split_view: glib::WeakRef<adw::OverlaySplitView>,
    /// Whether the sidebar was shown when fullscreen began; `None` once that
    /// has been put back.
    sidebar_before_fullscreen: Cell<Option<bool>>,
    tab_bar: adw::TabBar,
    /// Where the tab bar lives outside fullscreen — the notebook's container,
    /// as its first child, above the tab view.
    tab_bar_home: gtk4::Box,
}

/// Everything the fullscreen chrome handlers share.
struct State {
    window: glib::WeakRef<adw::ApplicationWindow>,
    toolbar_view: adw::ToolbarView,
    /// `None` for a detached session window.
    panels: Option<MainPanels>,
    revealer: gtk4::Revealer,
    /// The revealer's child: the header bar, and in the main window's
    /// fullscreen the tab bar.
    rows: gtk4::Box,
    drop_motion: gtk4::DropControllerMotion,
    /// Last pointer height over the window.
    last_pointer_y: Cell<f64>,
    tab_menu_open: Cell<bool>,
    hide_timer: RefCell<Option<glib::SourceId>>,
}

impl State {
    fn is_fullscreen(&self) -> bool {
        self.window.upgrade().is_some_and(|w| w.is_fullscreen())
    }

    /// Puts the chrome and the content layout into their fullscreen or
    /// windowed shape.
    ///
    /// The top-bar style has to change with the layout. Under the default `Flat`
    /// style a toolbar view's top bars have no background of their own — they
    /// rely on the content starting below them. Once the content extends under
    /// them, flat chrome is drawn straight over the session, which shows
    /// through it. `Raised` gives the top bars the opaque header-bar background
    /// and a shadow, so revealed chrome covers what is beneath it.
    ///
    /// Both directions switch without animation. Leaving fullscreen in
    /// particular must not slide: the content stops extending under the top
    /// bars at the same moment, so a sliding header would resize the session on
    /// every frame of the animation.
    fn apply_fullscreen(&self, fullscreen: bool) {
        self.cancel_hide();
        if fullscreen {
            self.toolbar_view
                .set_top_bar_style(adw::ToolbarStyle::Raised);
            self.toolbar_view.set_extend_content_to_top_edge(true);
            self.dock_tab_bar(true);
            self.set_revealed(false, false);
        } else {
            self.set_revealed(true, false);
            self.dock_tab_bar(false);
            self.toolbar_view.set_extend_content_to_top_edge(false);
            self.toolbar_view.set_top_bar_style(adw::ToolbarStyle::Flat);
        }
        self.sync_sidebar();
        if fullscreen {
            self.hide_overlaid_sidebar();
        }
    }

    /// Lays the sidebar over the session in fullscreen, and puts it back beside
    /// it, shown or hidden as it was, on the way out.
    ///
    /// `collapsed` belongs to the window's breakpoints as well, so it is derived
    /// from both on every change of either: a narrow window keeps its overlaid
    /// sidebar, and a wide one always gets the sidebar beside the session back.
    fn sync_sidebar(&self) {
        let (Some(window), Some(panels)) = (self.window.upgrade(), self.panels.as_ref()) else {
            return;
        };
        let Some(split_view) = panels.split_view.upgrade() else {
            return;
        };
        let narrow = window.current_breakpoint().is_some();
        let before = &panels.sidebar_before_fullscreen;
        if window.is_fullscreen() {
            // Beside the session means fullscreen has just begun, or a
            // breakpoint that stopped applying has put its own values back.
            if !split_view.is_collapsed() || before.get().is_none() {
                before.set(Some(split_view.shows_sidebar()));
                split_view.set_collapsed(true);
                split_view.set_show_sidebar(false);
            }
        } else {
            split_view.set_collapsed(narrow);
            // Kept for later while the window is still narrow.
            if !narrow && let Some(shown) = before.take() {
                split_view.set_show_sidebar(shown);
            }
        }
    }

    /// Closes the sidebar if fullscreen has laid it over the session.
    fn hide_overlaid_sidebar(&self) {
        if let Some(split_view) = self
            .panels
            .as_ref()
            .and_then(|panels| panels.split_view.upgrade())
        {
            split_view.set_show_sidebar(false);
        }
    }

    /// Moves the tab bar under the header (`true`) or back above the tab view.
    ///
    /// The tab bar stays bound to its tab view through `AdwTabBar:view`, and the
    /// `tab` action group the context menu uses is inserted on the tab bar
    /// itself, so both travel with it.
    fn dock_tab_bar(&self, in_chrome: bool) {
        let Some(MainPanels {
            tab_bar,
            tab_bar_home,
            ..
        }) = &self.panels
        else {
            return;
        };
        let (from, to) = if in_chrome {
            (tab_bar_home, &self.rows)
        } else {
            (&self.rows, tab_bar_home)
        };
        if tab_bar.parent().as_ref() != Some(from.upcast_ref::<gtk4::Widget>()) {
            return;
        }
        from.remove(tab_bar);
        if in_chrome {
            to.append(tab_bar);
        } else {
            to.prepend(tab_bar);
        }
    }

    /// Shows the chrome, sliding unless `animate` is false, and drops any
    /// pending hide.
    fn show(&self, animate: bool) {
        self.cancel_hide();
        self.set_revealed(true, animate);
    }

    fn set_revealed(&self, revealed: bool, animate: bool) {
        if animate {
            self.revealer.set_reveal_child(revealed);
        } else {
            // A zero duration makes the revealer jump straight to its target.
            let duration = self.revealer.transition_duration();
            self.revealer.set_transition_duration(0);
            self.revealer.set_reveal_child(revealed);
            self.revealer.set_transition_duration(duration);
        }
    }

    /// Whether the last pointer position is below everything stacked at the top
    /// of the window — the chrome while it is shown, plus any revealed banner.
    fn pointer_below(&self) -> bool {
        self.last_pointer_y.get() > f64::from(self.toolbar_view.top_bar_height())
    }

    /// Whether the chrome must stay up regardless of where the pointer is:
    ///
    /// - one of its menus is open — the header's menu buttons, or the tab
    ///   context menu;
    /// - a drag is in progress over the window, such as a tab being dragged out
    ///   of the tab bar into a split pane. Hiding the tab bar under a drag that
    ///   started there would take its source away mid-gesture.
    ///
    /// Keyboard focus is deliberately not a reason: GTK hands focus back to the
    /// menu button when its popover closes, so a focus rule would keep the
    /// chrome pinned after every menu use until the user clicked somewhere else.
    fn in_use(&self) -> bool {
        self.tab_menu_open.get()
            || self.drop_motion.contains_pointer()
            || contains_active_menu(self.rows.upcast_ref::<gtk4::Widget>())
    }

    /// Hides the chrome after [`HIDE_DELAY`] when a menu has just closed and the
    /// pointer is not up in the top bars.
    fn hide_soon_if_pointer_below(self: &Rc<Self>) {
        if self.is_fullscreen() && self.pointer_below() {
            self.schedule_hide_if_idle();
        }
    }

    /// Starts the [`HIDE_DELAY`] countdown unless one is already running — a
    /// longer [`TAB_SWITCH_LINGER`] is not cut short by pointer motion.
    fn schedule_hide_if_idle(self: &Rc<Self>) {
        if self.hide_timer.borrow().is_none() {
            self.schedule_hide(HIDE_DELAY);
        }
    }

    /// Hides the chrome after `delay`, if by then the pointer is below it and
    /// nothing is using it. A hide refused for those reasons is not retried
    /// here; the next pointer motion or menu close schedules a new one.
    fn schedule_hide(self: &Rc<Self>, delay: Duration) {
        self.cancel_hide();
        let state: Weak<Self> = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(delay, move || {
            let Some(state) = state.upgrade() else {
                return;
            };
            // The source has fired and is gone; forget it before anything can
            // try to remove it.
            state.hide_timer.borrow_mut().take();
            if state.is_fullscreen() && state.pointer_below() && !state.in_use() {
                state.set_revealed(false, true);
            }
        });
        *self.hide_timer.borrow_mut() = Some(source);
    }

    fn cancel_hide(&self) {
        if let Some(source) = self.hide_timer.borrow_mut().take() {
            source.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::layout_has_minimize;

    #[test]
    fn minimize_is_found_on_either_side_of_the_layout() {
        assert!(layout_has_minimize("appmenu:minimize,maximize,close"));
        assert!(layout_has_minimize("close,minimize:"));
        assert!(!layout_has_minimize("appmenu:close"));
        assert!(!layout_has_minimize(""));
    }
}
