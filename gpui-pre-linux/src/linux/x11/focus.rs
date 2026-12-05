//! The focus proxy of an X11 window.
//!
//! The X server delivers a key to the window under the pointer when that window lies inside
//! the focus window (`DeliverFocusedEvent` of `dix/events.c`), so while the focus lies on a GPUI
//! window, a key typed over a child window of another toolkit, such as a web view, goes to that
//! child. As GDK keeps the focus on a focus window of each top-level window
//! (`create_focus_window` of `gdkwindow-x11.c`) and XEmbed on a focus proxy, a GPUI window gives
//! the focus to its focus proxy: an `InputOnly` child window of size 1 x 1 at (-1, -1), which
//! lies under no pointer and selects the keys. The window names the proxy in its property
//! `_GPUI_FOCUS_PROXY`. Another client names the target of the keyboard, the proxy or a child
//! window of its own, in the property `_GPUI_FOCUS_TARGET` of the window, and GPUI alone moves
//! the focus inside its window to that target, in the Locally Active model of ICCCM 4.1.7.

use anyhow::{Context as _, anyhow};
use x11rb::{
    connection::Connection as _,
    protocol::{
        xinput::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

use super::{XINPUT_ALL_DEVICE_GROUPS, XcbAtoms, check_reply, get_reply};

/// The place of the focus proxy in its window, outside the area that the window shows.
const PROXY_X: i16 = -1;
const PROXY_Y: i16 = -1;

/// The focus state of a window and its proxy.
pub(crate) struct WindowFocus {
    pub(crate) proxy: xproto::Window,
    /// Whether the X input focus lies in the window, from an `XI_FocusIn` of the window with a
    /// detail other than `NotifyInferior` to such an `XI_FocusOut`.
    pub(crate) focused: bool,
    /// The time of the last activation of the window: the time of `WM_TAKE_FOCUS`, or of an
    /// `XI_FocusIn` after which GPUI gave the focus to the target.
    pub(crate) activation_time: Option<xproto::Timestamp>,
    /// The time of the last `XI_FocusIn` of this turn that left the focus on the window itself.
    pub(crate) focus_in_on_window: Option<xproto::Timestamp>,
}

impl WindowFocus {
    pub(crate) fn new(proxy: xproto::Window) -> Self {
        Self {
            proxy,
            focused: false,
            activation_time: None,
            focus_in_on_window: None,
        }
    }

    /// Records `time` as the time of the activation when it is later than the recorded one.
    pub(crate) fn record_activation(&mut self, time: xproto::Timestamp) {
        if time != x11rb::CURRENT_TIME
            && self
                .activation_time
                .is_none_or(|recorded| is_later(time, recorded))
        {
            self.activation_time = Some(time);
        }
    }
}

/// Whether the X server time `time` is later than `than`, with the wrap of the 32-bit time, as
/// GDK compares them (`XSERVER_TIME_IS_LATER` of `gdkprivate-x11.h`).
pub(crate) fn is_later(time: xproto::Timestamp, than: xproto::Timestamp) -> bool {
    (time > than && time - than < u32::MAX / 2) || (time < than && than - time > u32::MAX / 2)
}

/// Whether the client handles a focus event of `mode`: the focus events of a keyboard grab and of
/// its end leave the focus where it was.
pub(crate) fn is_handled_mode(mode: xinput::NotifyMode) -> bool {
    mode == xinput::NotifyMode::NORMAL || mode == xinput::NotifyMode::WHILE_GRABBED
}

/// Whether an `XI_FocusIn` of a window with `detail` leaves the focus on the window itself.
pub(crate) fn leaves_focus_on_window(detail: xinput::NotifyDetail) -> bool {
    detail == xinput::NotifyDetail::ANCESTOR
        || detail == xinput::NotifyDetail::NONLINEAR
        || detail == xinput::NotifyDetail::INFERIOR
}

/// Creates the focus proxy of `window`, maps it and names it in `_GPUI_FOCUS_PROXY` of `window`.
/// The proxy selects the core keys, which the client reads as keys of `window`, and the XInput 2
/// focus events, which the core event mask does not select.
pub(crate) fn create_focus_proxy(
    xcb: &XCBConnection,
    window: xproto::Window,
    atoms: &XcbAtoms,
) -> anyhow::Result<xproto::Window> {
    let proxy = xcb
        .generate_id()
        .context("X11: cannot generate the ID of the focus proxy")?;
    check_reply(
        || format!("X11 CreateWindow of the focus proxy of window {window:#x} failed."),
        xcb.create_window(
            0,
            proxy,
            window,
            PROXY_X,
            PROXY_Y,
            1,
            1,
            0,
            xproto::WindowClass::INPUT_ONLY,
            0,
            &xproto::CreateWindowAux::new()
                .event_mask(xproto::EventMask::KEY_PRESS | xproto::EventMask::KEY_RELEASE),
        ),
    )?;
    check_reply(
        || "X11 XiSelectEvents of the focus proxy failed.",
        xcb.xinput_xi_select_events(
            proxy,
            &[xinput::EventMask {
                deviceid: XINPUT_ALL_DEVICE_GROUPS,
                mask: vec![xinput::XIEventMask::FOCUS_IN | xinput::XIEventMask::FOCUS_OUT],
            }],
        ),
    )?;
    check_reply(
        || "X11 MapWindow of the focus proxy failed.",
        xcb.map_window(proxy),
    )?;
    check_reply(
        || "X11 ChangeProperty32 for _GPUI_FOCUS_PROXY failed.",
        xcb.change_property32(
            xproto::PropMode::REPLACE,
            window,
            atoms._GPUI_FOCUS_PROXY,
            xproto::AtomEnum::WINDOW,
            &[proxy],
        ),
    )?;
    Ok(proxy)
}

/// Reads the target of the keyboard of `window`: the window that `_GPUI_FOCUS_TARGET` of
/// `window` names, or `proxy` without the property. A property that names no one window is an
/// error.
pub(crate) fn read_focus_target(
    xcb: &XCBConnection,
    window: xproto::Window,
    proxy: xproto::Window,
    atoms: &XcbAtoms,
) -> anyhow::Result<xproto::Window> {
    let reply = get_reply(
        || format!("X11 GetProperty of _GPUI_FOCUS_TARGET of window {window:#x} failed."),
        xcb.get_property(
            false,
            window,
            atoms._GPUI_FOCUS_TARGET,
            xproto::AtomEnum::ANY,
            0,
            2,
        ),
    )?;
    if reply.type_ == x11rb::NONE {
        return Ok(proxy);
    }
    let values = (reply.type_ == u32::from(xproto::AtomEnum::WINDOW))
        .then(|| reply.value32())
        .flatten()
        .map(|values| values.collect::<Vec<_>>());
    match values.as_deref() {
        Some(&[target]) if reply.bytes_after == 0 => Ok(target),
        _ => Err(anyhow!(
            "_GPUI_FOCUS_TARGET of window {window:#x} holds type {}, format {} and {} items, not one WINDOW",
            reply.type_,
            reply.format,
            reply.value_len
        )),
    }
}

/// Gives the X input focus to `target` with `time`. The focus returns to the parent of `target`
/// when `target` becomes unviewable.
pub(crate) fn give_focus(
    xcb: &XCBConnection,
    target: xproto::Window,
    time: xproto::Timestamp,
) -> anyhow::Result<()> {
    check_reply(
        || format!("X11 SetInputFocus to window {target:#x} at time {time} failed."),
        xcb.set_input_focus(xproto::InputFocus::PARENT, target, time),
    )
}

/// Gives the focus to the target of the keyboard of `window` with `time` while the focus lies on
/// `window` itself, inside a grab of the X server, so no focus change of another client falls
/// between the reading and the move, as mutter grabs the server around its focus requests
/// (`meta_x11_display_set_input_focus_internal` of `meta-x11-display.c`). Inside the grab the
/// client sends only GetInputFocus, GetProperty and SetInputFocus; the check of the ungrab
/// flushes the connection, since the X server handles no request of another connection until it
/// handles the ungrab. Returns whether the focus lay on `window`.
pub(crate) fn move_focus_from_window(
    xcb: &XCBConnection,
    window: xproto::Window,
    proxy: xproto::Window,
    atoms: &XcbAtoms,
    time: xproto::Timestamp,
) -> anyhow::Result<bool> {
    check_reply(|| "X11 GrabServer failed.", xcb.grab_server())?;
    let moved = (|| -> anyhow::Result<bool> {
        let focus = get_reply(|| "X11 GetInputFocus failed.", xcb.get_input_focus())?.focus;
        if focus != window {
            return Ok(false);
        }
        let target = read_focus_target(xcb, window, proxy, atoms)?;
        give_focus(xcb, target, time)?;
        Ok(true)
    })();
    let ungrabbed = check_reply(|| "X11 UngrabServer failed.", xcb.ungrab_server());
    let moved = moved?;
    ungrabbed?;
    Ok(moved)
}

/// Sets `_NET_WM_USER_TIME` of `window` to the time of a key or a press of a person, as GDK sets
/// it for its windows (`gdk_x11_window_set_user_time` of `gdkwindow-x11.c`).
pub(crate) fn set_user_time(
    xcb: &XCBConnection,
    window: xproto::Window,
    time: xproto::Timestamp,
    atoms: &XcbAtoms,
) -> anyhow::Result<()> {
    check_reply(
        || format!("X11 ChangeProperty32 for _NET_WM_USER_TIME of window {window:#x} failed."),
        xcb.change_property32(
            xproto::PropMode::REPLACE,
            window,
            atoms._NET_WM_USER_TIME,
            xproto::AtomEnum::CARDINAL,
            &[time],
        ),
    )
}

/// Reads a key of the focus proxy as a key of its `window`: no child window, and the coordinates
/// moved by the place of the proxy in `window`.
pub(crate) fn key_event_of_window(
    mut event: xproto::KeyPressEvent,
    window: xproto::Window,
) -> xproto::KeyPressEvent {
    event.event = window;
    event.child = x11rb::NONE;
    event.event_x += PROXY_X;
    event.event_y += PROXY_Y;
    event
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        os::fd::AsRawFd as _,
        rc::Rc,
        sync::mpsc,
        time::{Duration, Instant},
    };

    use anyhow::{Context as _, anyhow, ensure};
    use gpui::{
        AppContext as _, Application, Bounds, Context, IntoElement, QuitMode, Render, Window,
        WindowBounds, WindowOptions, WindowingModes, point, px, size,
    };
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use x11rb::{
        connection::Connection as _,
        properties::WmHints,
        protocol::{
            Event,
            xproto::{self, ConnectionExt as _},
            xtest::ConnectionExt as _,
        },
        wrapper::ConnectionExt as _,
        xcb_ffi::XCBConnection,
    };

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::Empty
        }
    }

    /// Reads the next event of `connection`, waiting on its socket until `deadline`.
    fn next_event(connection: &XCBConnection, deadline: Instant) -> anyhow::Result<Option<Event>> {
        loop {
            if let Some(event) = connection.poll_for_event()? {
                return Ok(Some(event));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let mut descriptor = libc::pollfd {
                fd: connection.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `descriptor` is one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut descriptor, 1, left.as_millis() as i32 + 1) };
            ensure!(
                ready >= 0,
                "poll failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    /// Reads events until `matches` takes one or `timeout` passes, and returns the events that
    /// came before it with the event that matched, if one did.
    fn wait_for(
        connection: &XCBConnection,
        timeout: Duration,
        mut matches: impl FnMut(&Event) -> bool,
    ) -> anyhow::Result<(Vec<Event>, Option<Event>)> {
        let deadline = Instant::now() + timeout;
        let mut before = Vec::new();
        while let Some(event) = next_event(connection, deadline)? {
            if matches(&event) {
                return Ok((before, Some(event)));
            }
            before.push(event);
        }
        Ok((before, None))
    }

    /// Reads the events that the X server sent before it answered a round trip.
    fn drain(connection: &XCBConnection) -> anyhow::Result<Vec<Event>> {
        connection.get_input_focus()?.reply()?;
        let mut events = Vec::new();
        while let Some(event) = connection.poll_for_event()? {
            events.push(event);
        }
        Ok(events)
    }

    fn intern(connection: &XCBConnection, name: &str) -> anyhow::Result<xproto::Atom> {
        Ok(connection
            .intern_atom(false, name.as_bytes())?
            .reply()?
            .atom)
    }

    fn keycode_of(connection: &XCBConnection, keysym: u32) -> anyhow::Result<u8> {
        let setup = connection.setup();
        let count = setup.max_keycode - setup.min_keycode + 1;
        let mapping = connection
            .get_keyboard_mapping(setup.min_keycode, count)?
            .reply()?;
        let per_keycode = usize::from(mapping.keysyms_per_keycode);
        let index = mapping
            .keysyms
            .iter()
            .position(|candidate| *candidate == keysym)
            .with_context(|| format!("no keycode types the keysym {keysym:#x}"))?;
        Ok(setup.min_keycode + (index / per_keycode) as u8)
    }

    /// Types the key of `keysym` through XTEST, as a person types it.
    fn type_key(
        connection: &XCBConnection,
        root: xproto::Window,
        keysym: u32,
    ) -> anyhow::Result<()> {
        let keycode = keycode_of(connection, keysym)?;
        for event_type in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
            connection
                .xtest_fake_input(event_type, keycode, x11rb::CURRENT_TIME, root, 0, 0, 0)?
                .check()?;
        }
        Ok(())
    }

    fn input_focus(connection: &XCBConnection) -> anyhow::Result<xproto::Window> {
        Ok(connection.get_input_focus()?.reply()?.focus)
    }

    fn window_property(
        connection: &XCBConnection,
        window: xproto::Window,
        property: xproto::Atom,
    ) -> anyhow::Result<Option<xproto::Window>> {
        let reply = connection
            .get_property(false, window, property, xproto::AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        Ok(reply.value32().and_then(|mut values| values.next()))
    }

    /// Waits until the active state of the GPUI window becomes `expected`, and returns the
    /// states that `active` reported until then.
    fn wait_for_active(
        active: &mpsc::Receiver<bool>,
        expected: bool,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut reported = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match active.recv_timeout(left) {
                Ok(state) if state == expected => return Ok(()),
                Ok(state) => reported.push(state),
                Err(error) => {
                    return Err(anyhow!(
                        "the active state of the GPUI window did not become {expected}: it reported {reported:?}, then {error}"
                    ));
                }
            }
        }
    }

    fn is_key_press_of(event: &Event, window: xproto::Window) -> bool {
        matches!(event, Event::KeyPress(key) if key.event == window)
    }

    fn is_focus_in_of(event: &Event, window: xproto::Window) -> bool {
        matches!(event, Event::FocusIn(focus) if focus.event == window)
    }

    /// The steps of the library and of a window manager, on a connection of their own, against
    /// the GPUI window `window`. `keys` receives each key that GPUI dispatches and `active` each
    /// change of the active state of the window.
    fn act_as_the_library(
        window: xproto::Window,
        keys: mpsc::Receiver<String>,
        active: mpsc::Receiver<bool>,
    ) -> anyhow::Result<()> {
        const WAIT: Duration = Duration::from_secs(10);
        let (connection, screen) =
            XCBConnection::connect(None).context("no X server at DISPLAY")?;
        let root = connection.setup().roots[screen].root;
        connection
            .xtest_get_version(2, 2)?
            .reply()
            .context("the X server has no XTEST")?;
        let focus_proxy_atom = intern(&connection, "_GPUI_FOCUS_PROXY")?;
        let focus_target_atom = intern(&connection, "_GPUI_FOCUS_TARGET")?;
        let protocols_atom = intern(&connection, "WM_PROTOCOLS")?;
        let delete_window_atom = intern(&connection, "WM_DELETE_WINDOW")?;
        let take_focus_atom = intern(&connection, "WM_TAKE_FOCUS")?;
        let user_time_atom = intern(&connection, "_NET_WM_USER_TIME")?;

        connection
            .change_window_attributes(
                window,
                &xproto::ChangeWindowAttributesAux::new().event_mask(
                    xproto::EventMask::STRUCTURE_NOTIFY
                        | xproto::EventMask::FOCUS_CHANGE
                        | xproto::EventMask::PROPERTY_CHANGE,
                ),
            )?
            .check()?;
        if connection.get_window_attributes(window)?.reply()?.map_state
            != xproto::MapState::VIEWABLE
        {
            let (_, mapped) = wait_for(
                &connection,
                WAIT,
                |event| matches!(event, Event::MapNotify(map) if map.window == window),
            )?;
            ensure!(
                mapped.is_some(),
                "the GPUI window {window:#x} was not mapped"
            );
        }

        // A view: a child window of the GPUI window under the pointer that selects the keys, as
        // GDK selects them on the composition window.
        let view = connection.generate_id()?;
        connection
            .create_window(
                0,
                view,
                window,
                0,
                0,
                400,
                300,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new().event_mask(
                    xproto::EventMask::KEY_PRESS
                        | xproto::EventMask::KEY_RELEASE
                        | xproto::EventMask::FOCUS_CHANGE,
                ),
            )?
            .check()?;
        connection.map_window(view)?.check()?;
        connection
            .warp_pointer(x11rb::NONE, view, 0, 0, 0, 0, 20, 20)?
            .check()?;

        // The window manager gives the GPUI window the focus, as it does without WM_TAKE_FOCUS.
        connection
            .set_input_focus(xproto::InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
            .check()?;
        wait_for_active(&active, true, WAIT)?;
        // GPUI moves the focus from its window into the target of the keyboard, a child window.
        wait_for(&connection, Duration::from_secs(2), |event| {
            matches!(event, Event::FocusOut(focus)
                if focus.event == window && focus.detail == xproto::NotifyDetail::INFERIOR)
        })?;
        let focus = input_focus(&connection)?;

        type_key(&connection, root, 'a' as u32)?;
        let key = keys.recv_timeout(Duration::from_secs(5));
        let view_keys = drain(&connection)?
            .iter()
            .filter(|event| is_key_press_of(event, view))
            .count();
        ensure!(
            key.as_deref() == Ok("a"),
            "GPUI received {key:?} for the key a typed over the view {view:#x}, with the focus on \
             {focus:#x}, and the view received {view_keys} key presses"
        );
        ensure!(view_keys == 0, "the view received {view_keys} key presses");

        // The focus proxy.
        let proxy = window_property(&connection, window, focus_proxy_atom)?
            .context("the GPUI window names no _GPUI_FOCUS_PROXY")?;
        ensure!(
            focus == proxy,
            "the focus lies on {focus:#x}, not on the proxy {proxy:#x}"
        );
        let tree = connection.query_tree(proxy)?.reply()?;
        ensure!(
            tree.parent == window,
            "the parent of the proxy is {:#x}",
            tree.parent
        );
        let geometry = connection.get_geometry(proxy)?.reply()?;
        ensure!(
            (geometry.x, geometry.y, geometry.width, geometry.height) == (-1, -1, 1, 1),
            "the proxy lies at {geometry:?}"
        );
        let attributes = connection.get_window_attributes(proxy)?.reply()?;
        ensure!(
            attributes.class == xproto::WindowClass::INPUT_ONLY,
            "the proxy is of class {:?}",
            attributes.class
        );
        ensure!(
            attributes.map_state == xproto::MapState::VIEWABLE,
            "the proxy is {:?}",
            attributes.map_state
        );
        ensure!(
            attributes
                .all_event_masks
                .contains(xproto::EventMask::KEY_PRESS | xproto::EventMask::KEY_RELEASE),
            "the proxy selects {:?}",
            attributes.all_event_masks
        );

        // The Locally Active model of ICCCM 4.1.7.
        let protocols = connection
            .get_property(false, window, protocols_atom, xproto::AtomEnum::ATOM, 0, 16)?
            .reply()?
            .value32()
            .context("WM_PROTOCOLS of the GPUI window is not a list of atoms")?
            .collect::<Vec<_>>();
        ensure!(
            protocols.contains(&take_focus_atom) && protocols.contains(&delete_window_atom),
            "WM_PROTOCOLS of the GPUI window is {protocols:?}"
        );
        let hints = WmHints::get(&connection, window)?.reply()?;
        ensure!(
            hints.as_ref().and_then(|hints| hints.input) == Some(true),
            "WM_HINTS of the GPUI window is {hints:?}"
        );
        let user_time = connection
            .get_property(
                false,
                window,
                user_time_atom,
                xproto::AtomEnum::CARDINAL,
                0,
                1,
            )?
            .reply()?
            .value32()
            .and_then(|mut values| values.next());
        ensure!(
            user_time.is_some_and(|time| time != 0),
            "_NET_WM_USER_TIME of the GPUI window is {user_time:?} after a key"
        );

        // The library names the view as the target of the keyboard.
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                focus_target_atom,
                xproto::AtomEnum::WINDOW,
                &[view],
            )?
            .check()?;
        let (_, focused) = wait_for(&connection, WAIT, |event| is_focus_in_of(event, view))?;
        ensure!(
            focused.is_some(),
            "GPUI did not give the focus to the target {view:#x}"
        );
        type_key(&connection, root, 'b' as u32)?;
        let (_, pressed) = wait_for(&connection, WAIT, |event| is_key_press_of(event, view))?;
        ensure!(pressed.is_some(), "the view received no key press");
        let reported = active.try_iter().collect::<Vec<_>>();
        ensure!(
            !reported.contains(&false),
            "the GPUI window reported the active states {reported:?} while the view took the keyboard"
        );

        // Without the property, the proxy is the target again.
        connection
            .delete_property(window, focus_target_atom)?
            .check()?;
        wait_for(
            &connection,
            WAIT,
            |event| matches!(event, Event::FocusOut(focus) if focus.event == view),
        )?;
        let focus = input_focus(&connection)?;
        ensure!(
            focus == proxy,
            "the focus lies on {focus:#x}, not on the proxy {proxy:#x}, after the deletion of the target"
        );
        type_key(&connection, root, 'c' as u32)?;
        let key = keys.recv_timeout(Duration::from_secs(5));
        ensure!(
            key.as_deref() == Ok("c"),
            "GPUI received {key:?} after the key b of the view, not c"
        );

        // A focus outside the window makes it inactive, and a change of the target then moves no
        // focus.
        connection
            .set_input_focus(xproto::InputFocus::PARENT, root, x11rb::CURRENT_TIME)?
            .check()?;
        wait_for_active(&active, false, WAIT)?;
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                focus_target_atom,
                xproto::AtomEnum::WINDOW,
                &[view],
            )?
            .check()?;
        let (_, changed) = wait_for(&connection, WAIT, |event| {
            matches!(event, Event::PropertyNotify(property)
                if property.window == window && property.atom == focus_target_atom)
        })?;
        let Some(Event::PropertyNotify(changed)) = changed else {
            return Err(anyhow!(
                "the X server sent no PropertyNotify of _GPUI_FOCUS_TARGET"
            ));
        };
        drain(&connection)?;
        let focus = input_focus(&connection)?;
        ensure!(
            focus == root,
            "the focus moved to {focus:#x} at a change of the target of an inactive window"
        );

        // WM_TAKE_FOCUS, with the time of the event that activates the window, gives the focus to
        // the target with that time.
        let take_focus = xproto::ClientMessageEvent::new(
            32,
            window,
            protocols_atom,
            [take_focus_atom, changed.time, 0, 0, 0],
        );
        connection
            .send_event(false, window, xproto::EventMask::NO_EVENT, take_focus)?
            .check()?;
        let (_, focused) = wait_for(&connection, WAIT, |event| is_focus_in_of(event, view))?;
        ensure!(
            focused.is_some(),
            "GPUI did not give the focus to the target at WM_TAKE_FOCUS"
        );
        wait_for_active(&active, true, WAIT)?;

        connection
            .delete_property(window, focus_target_atom)?
            .check()?;
        connection
            .set_input_focus(xproto::InputFocus::PARENT, root, x11rb::CURRENT_TIME)?
            .check()?;
        connection.destroy_window(view)?.check()?;
        Ok(())
    }

    #[test]
    fn a_later_time_follows_the_wrap_of_the_x_server_time() {
        assert!(super::is_later(2, 1));
        assert!(!super::is_later(1, 2));
        assert!(!super::is_later(5, 5));
        // A time just after the wrap is later than a time just before it.
        assert!(super::is_later(3, u32::MAX - 3));
        assert!(!super::is_later(u32::MAX - 3, 3));
    }

    #[test]
    fn an_activation_records_only_a_later_time() {
        let mut focus = super::WindowFocus::new(7);
        focus.record_activation(x11rb::CURRENT_TIME);
        assert_eq!(focus.activation_time, None);
        focus.record_activation(100);
        focus.record_activation(90);
        assert_eq!(focus.activation_time, Some(100));
        focus.record_activation(110);
        assert_eq!(focus.activation_time, Some(110));
    }

    #[test]
    fn a_key_of_the_proxy_is_a_key_of_its_window_at_the_place_of_the_proxy() {
        let key = xproto::KeyPressEvent {
            response_type: xproto::KEY_PRESS_EVENT,
            detail: 38,
            sequence: 0,
            time: 1000,
            root: 1,
            event: 0x200001,
            child: 0x200002,
            root_x: 120,
            root_y: 140,
            event_x: 21,
            event_y: 31,
            state: xproto::KeyButMask::SHIFT,
            same_screen: true,
        };
        let key = super::key_event_of_window(key, 0x200000);
        assert_eq!(
            (key.event, key.child, key.event_x, key.event_y),
            (0x200000, x11rb::NONE, 20, 30)
        );
        assert_eq!(
            (key.detail, key.time, key.state),
            (38, 1000, xproto::KeyButMask::SHIFT)
        );
    }

    #[test]
    fn the_focus_events_of_a_grab_are_not_handled() {
        use x11rb::protocol::xinput::{NotifyDetail, NotifyMode};
        assert!(super::is_handled_mode(NotifyMode::NORMAL));
        assert!(super::is_handled_mode(NotifyMode::WHILE_GRABBED));
        for mode in [
            NotifyMode::GRAB,
            NotifyMode::UNGRAB,
            NotifyMode::PASSIVE_GRAB,
            NotifyMode::PASSIVE_UNGRAB,
        ] {
            assert!(!super::is_handled_mode(mode));
        }
        for detail in [
            NotifyDetail::ANCESTOR,
            NotifyDetail::NONLINEAR,
            NotifyDetail::INFERIOR,
        ] {
            assert!(super::leaves_focus_on_window(detail));
        }
        for detail in [
            NotifyDetail::VIRTUAL,
            NotifyDetail::NONLINEAR_VIRTUAL,
            NotifyDetail::POINTER,
            NotifyDetail::POINTER_ROOT,
            NotifyDetail::NONE,
        ] {
            assert!(!super::leaves_focus_on_window(detail));
        }
    }

    #[test]
    #[ignore = "opens a GPUI window on the X server of DISPLAY and types through XTEST: run it on an Xvfb display without a window manager"]
    fn a_key_typed_over_a_view_goes_to_the_target_of_the_keyboard_of_the_gpui_window() {
        let outcome = Rc::new(RefCell::new(None));
        Application::with_platform(crate::linux::linux_platform(WindowingModes::X11))
            .with_quit_mode(QuitMode::Explicit)
            .run({
                let outcome = outcome.clone();
                move |cx| {
                    let (keys_sender, keys) = mpsc::channel();
                    let (active_sender, active) = mpsc::channel();
                    cx.intercept_keystrokes(move |event, _, _| {
                        keys_sender.send(event.keystroke.key.clone()).ok();
                    })
                    .detach();
                    let options = WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            point(px(0.), px(0.)),
                            size(px(400.), px(300.)),
                        ))),
                        ..WindowOptions::default()
                    };
                    let handle = cx
                        .open_window(options, |window, cx| {
                            cx.new(|cx| {
                                cx.observe_window_activation(window, move |_, window, _| {
                                    active_sender.send(window.is_window_active()).ok();
                                })
                                .detach();
                                Blank
                            })
                        })
                        .expect("open a GPUI window");
                    let x_window = handle
                        .update(cx, |_, window, _| {
                            match window.window_handle().map(|handle| handle.as_raw()) {
                                Ok(RawWindowHandle::Xcb(handle)) => handle.window.get(),
                                other => panic!("the GPUI window has the handle {other:?}"),
                            }
                        })
                        .expect("read the X window of the GPUI window");
                    let (done, finished) = futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        done.send(act_as_the_library(x_window, keys, active)).ok();
                    });
                    cx.spawn(async move |cx| {
                        let result = finished.await.expect("the library thread ended");
                        *outcome.borrow_mut() = Some(result);
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                }
            });
        let outcome = outcome
            .borrow_mut()
            .take()
            .expect("the test did not complete");
        if let Err(error) = outcome {
            panic!("{error:#}");
        }
    }
}
