//! The refresh rate that paces the frames of an X11 window: the rate of the
//! CRTC that holds the window, read from RandR.

use std::time::Duration;

use anyhow::Context as _;
use gpui::{Bounds, point, size};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
};

/// A CRTC that scans out a part of the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Crtc {
    pub id: randr::Crtc,
    /// The part of the screen that the CRTC scans out, in root window
    /// coordinates.
    pub bounds: Bounds<i32>,
    /// The refresh period of the mode of the CRTC, or `None` when the mode
    /// gives no dot clock or no total, so the X server reports no rate.
    pub period: Option<Duration>,
}

/// What paces the frames of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FramePacing {
    /// The refresh period of the CRTC that holds the window.
    Crtc { crtc: randr::Crtc, period: Duration },
    /// The completion of a Present `NotifyMSC` request on the window, which
    /// the X server sends at the next vertical blank of the CRTC that it
    /// chooses for the window, or at the interval of its own vertical blank
    /// when no CRTC holds the window. `crtc` names the CRTC that holds the
    /// window and reports no refresh rate, and is `None` when no CRTC holds
    /// the window.
    Presentation { crtc: Option<randr::Crtc> },
}

/// Reads the enabled CRTCs of the screen of `root`.
pub(crate) fn read_crtcs(
    connection: &impl Connection,
    root: xproto::Window,
) -> anyhow::Result<Vec<Crtc>> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()
        .context("RandR GetScreenResourcesCurrent failed")?;
    let cookies = resources
        .crtcs
        .iter()
        .map(|&crtc| {
            connection
                .randr_get_crtc_info(crtc, resources.config_timestamp)
                .map(|cookie| (crtc, cookie))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut crtcs = Vec::with_capacity(cookies.len());
    for (crtc, cookie) in cookies {
        let info = cookie
            .reply()
            .with_context(|| format!("RandR GetCrtcInfo of CRTC {crtc} failed"))?;
        if info.mode == 0 {
            continue;
        }
        let mode = resources
            .modes
            .iter()
            .find(|mode| mode.id == info.mode)
            .with_context(|| {
                format!(
                    "RandR lists no mode {} of CRTC {crtc} in the screen resources",
                    info.mode
                )
            })?;
        crtcs.push(Crtc {
            id: crtc,
            bounds: Bounds::new(
                point(info.x.into(), info.y.into()),
                size(info.width.into(), info.height.into()),
            ),
            period: mode_refresh_period(mode),
        });
    }
    Ok(crtcs)
}

/// Reads the frame of `window` in the coordinates of `root`.
pub(crate) fn read_window_frame(
    connection: &impl Connection,
    window: xproto::Window,
    root: xproto::Window,
) -> anyhow::Result<Bounds<i32>> {
    let origin = connection.translate_coordinates(window, root, 0, 0)?;
    let geometry = connection.get_geometry(window)?;
    let origin = origin
        .reply()
        .with_context(|| format!("TranslateCoordinates of window {window:#x} failed"))?;
    let geometry = geometry
        .reply()
        .with_context(|| format!("GetGeometry of window {window:#x} failed"))?;
    Ok(Bounds::new(
        point(origin.dst_x.into(), origin.dst_y.into()),
        size(geometry.width.into(), geometry.height.into()),
    ))
}

/// Selects the RandR screen change and CRTC change events on `root`, which
/// the X server sends when a CRTC is added, removed, moved or changes its
/// mode.
pub(crate) fn select_crtc_changes(
    connection: &impl Connection,
    root: xproto::Window,
) -> anyhow::Result<()> {
    connection
        .randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE,
        )?
        .check()
        .context("RandR SelectInput failed")
}

/// The refresh period of `mode`, computed as xrandr computes the rate of a
/// mode: the dot clock over the horizontal total times the vertical total,
/// which a double scan mode doubles and an interlaced mode halves.
pub(crate) fn mode_refresh_period(mode: &randr::ModeInfo) -> Option<Duration> {
    let mut pixels = u64::from(mode.htotal) * u64::from(mode.vtotal);
    let mut dot_clock = u64::from(mode.dot_clock);
    if pixels == 0 || dot_clock == 0 {
        return None;
    }
    if mode.mode_flags.contains(randr::ModeFlag::DOUBLE_SCAN) {
        pixels *= 2;
    }
    if mode.mode_flags.contains(randr::ModeFlag::INTERLACE) {
        dot_clock *= 2;
    }
    Some(Duration::from_nanos(pixels * 1_000_000_000 / dot_clock))
}

/// The CRTC that holds a window with the frame `frame`: the CRTC whose
/// bounds have the largest intersection with the frame, the first listed of
/// equal ones, and `None` when the frame intersects no CRTC.
pub(crate) fn crtc_holding(frame: Bounds<i32>, crtcs: &[Crtc]) -> Option<&Crtc> {
    let mut holding: Option<(&Crtc, i64)> = None;
    for crtc in crtcs {
        let area = intersection_area(frame, crtc.bounds);
        if area > 0 && holding.is_none_or(|(_, largest)| area > largest) {
            holding = Some((crtc, area));
        }
    }
    holding.map(|(crtc, _)| crtc)
}

/// What paces the frames of a window with the frame `frame` among `crtcs`.
pub(crate) fn frame_pacing(frame: Bounds<i32>, crtcs: &[Crtc]) -> FramePacing {
    match crtc_holding(frame, crtcs) {
        Some(&Crtc {
            id,
            period: Some(period),
            ..
        }) => FramePacing::Crtc { crtc: id, period },
        Some(&Crtc {
            id, period: None, ..
        }) => FramePacing::Presentation { crtc: Some(id) },
        None => FramePacing::Presentation { crtc: None },
    }
}

fn intersection_area(a: Bounds<i32>, b: Bounds<i32>) -> i64 {
    let left = i64::from(a.origin.x).max(i64::from(b.origin.x));
    let top = i64::from(a.origin.y).max(i64::from(b.origin.y));
    let right = (i64::from(a.origin.x) + i64::from(a.size.width))
        .min(i64::from(b.origin.x) + i64::from(b.size.width));
    let bottom = (i64::from(a.origin.y) + i64::from(a.size.height))
        .min(i64::from(b.origin.y) + i64::from(b.size.height));
    (right - left).max(0) * (bottom - top).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{protocol::Event, xcb_ffi::XCBConnection};

    fn bounds(x: i32, y: i32, width: i32, height: i32) -> Bounds<i32> {
        Bounds::new(point(x, y), size(width, height))
    }

    fn mode(dot_clock: u32, htotal: u16, vtotal: u16, flags: randr::ModeFlag) -> randr::ModeInfo {
        randr::ModeInfo {
            id: 1,
            width: 1920,
            height: 1080,
            dot_clock,
            hsync_start: 0,
            hsync_end: 0,
            htotal,
            hskew: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal,
            name_len: 0,
            mode_flags: flags,
        }
    }

    const LEFT: Crtc = Crtc {
        id: 10,
        bounds: Bounds {
            origin: gpui::Point { x: 0, y: 0 },
            size: gpui::Size {
                width: 1920,
                height: 1080,
            },
        },
        period: Some(Duration::from_nanos(16_666_666)),
    };

    const RIGHT: Crtc = Crtc {
        id: 11,
        bounds: Bounds {
            origin: gpui::Point { x: 1920, y: 0 },
            size: gpui::Size {
                width: 2560,
                height: 1440,
            },
        },
        period: Some(Duration::from_nanos(6_944_444)),
    };

    #[test]
    fn the_crtc_with_the_largest_intersection_holds_the_window() {
        // 120 columns of the window lie on the left CRTC and 280 on the right one.
        let frame = bounds(1800, 100, 400, 300);
        assert_eq!(crtc_holding(frame, &[LEFT, RIGHT]), Some(&RIGHT));
        assert_eq!(crtc_holding(frame, &[RIGHT, LEFT]), Some(&RIGHT));
        assert_eq!(
            frame_pacing(frame, &[LEFT, RIGHT]),
            FramePacing::Crtc {
                crtc: 11,
                period: Duration::from_nanos(6_944_444)
            }
        );
    }

    #[test]
    fn a_window_that_moves_to_another_crtc_takes_the_rate_of_that_crtc() {
        assert_eq!(
            frame_pacing(bounds(100, 100, 400, 300), &[LEFT, RIGHT]),
            FramePacing::Crtc {
                crtc: 10,
                period: Duration::from_nanos(16_666_666)
            }
        );
        assert_eq!(
            frame_pacing(bounds(2100, 100, 400, 300), &[LEFT, RIGHT]),
            FramePacing::Crtc {
                crtc: 11,
                period: Duration::from_nanos(6_944_444)
            }
        );
    }

    #[test]
    fn the_first_listed_of_equal_intersections_holds_the_window() {
        let frame = bounds(1720, 100, 400, 300);
        assert_eq!(crtc_holding(frame, &[LEFT, RIGHT]), Some(&LEFT));
        assert_eq!(crtc_holding(frame, &[RIGHT, LEFT]), Some(&RIGHT));
    }

    #[test]
    fn a_window_outside_every_crtc_is_paced_by_the_presentation() {
        let frame = bounds(5000, 5000, 400, 300);
        assert_eq!(crtc_holding(frame, &[LEFT, RIGHT]), None);
        assert_eq!(
            frame_pacing(frame, &[LEFT, RIGHT]),
            FramePacing::Presentation { crtc: None }
        );
        // A window that touches a CRTC only at an edge has no intersection with it.
        assert_eq!(
            crtc_holding(bounds(4480, 0, 100, 100), &[LEFT, RIGHT]),
            None
        );
        assert_eq!(crtc_holding(bounds(0, 0, 400, 300), &[]), None);
    }

    #[test]
    fn a_window_on_a_crtc_without_a_rate_is_paced_by_the_presentation() {
        let unknown = Crtc {
            period: None,
            ..RIGHT
        };
        assert_eq!(
            frame_pacing(bounds(2100, 100, 400, 300), &[LEFT, unknown]),
            FramePacing::Presentation { crtc: Some(11) }
        );
    }

    /// Sends round trips to the X server until it delivers a RandR screen
    /// change or CRTC change event, which the server sends at the latest
    /// before it answers a later request.
    fn wait_for_crtc_change(connection: &XCBConnection) -> bool {
        for _ in 0..1000 {
            while let Some(event) = connection.poll_for_event().expect("X11 connection failed") {
                match event {
                    Event::RandrScreenChangeNotify(_) => return true,
                    Event::RandrNotify(event) if event.sub_code == randr::Notify::CRTC_CHANGE => {
                        return true;
                    }
                    _ => {}
                }
            }
            connection
                .get_input_focus()
                .expect("GetInputFocus failed")
                .reply()
                .expect("GetInputFocus failed");
        }
        false
    }

    #[test]
    #[ignore = "changes the CRTC mode of the X server of DISPLAY: run it on an Xvfb display"]
    fn the_crtc_of_an_xvfb_window_reports_the_rate_of_the_mode_that_randr_sets() {
        let (connection, screen) = XCBConnection::connect(None).expect("no X server at DISPLAY");
        let root = connection.setup().roots[screen].root;
        select_crtc_changes(&connection, root).unwrap();
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                10,
                20,
                300,
                200,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        let frame = read_window_frame(&connection, window, root).unwrap();
        assert_eq!(frame, bounds(10, 20, 300, 200));

        // Xvfb gives the mode of its one CRTC no dot clock, so the X server
        // reports no rate and the window is paced by the presentation.
        let crtcs = read_crtcs(&connection, root).unwrap();
        let [crtc] = crtcs[..] else {
            panic!("Xvfb lists the CRTCs {crtcs:?}, not one");
        };
        assert_eq!(crtc.period, None);
        assert_eq!(
            frame_pacing(frame, &crtcs),
            FramePacing::Presentation {
                crtc: Some(crtc.id)
            }
        );

        // A mode of 75 Hz: 75 MHz over 1000 x 1000.
        let info = connection
            .randr_get_crtc_info(crtc.id, x11rb::CURRENT_TIME)
            .unwrap()
            .reply()
            .unwrap();
        let output = info.outputs[0];
        let name = b"crtc-rate-75";
        let mode = connection
            .randr_create_mode(
                root,
                randr::ModeInfo {
                    width: info.width,
                    height: info.height,
                    dot_clock: 75_000_000,
                    htotal: 1000,
                    vtotal: 1000,
                    name_len: name.len() as u16,
                    ..mode(0, 0, 0, randr::ModeFlag::default())
                },
                name,
            )
            .unwrap()
            .reply()
            .unwrap()
            .mode;
        connection
            .randr_add_output_mode(output, mode)
            .unwrap()
            .check()
            .unwrap();
        let set = |mode| {
            let resources = connection
                .randr_get_screen_resources_current(root)
                .unwrap()
                .reply()
                .unwrap();
            connection
                .randr_set_crtc_config(
                    crtc.id,
                    x11rb::CURRENT_TIME,
                    resources.config_timestamp,
                    info.x,
                    info.y,
                    mode,
                    randr::Rotation::ROTATE0,
                    &[output],
                )
                .unwrap()
                .reply()
                .unwrap()
                .status
        };
        let set_status = set(mode);
        let announced = wait_for_crtc_change(&connection);
        let at_75 = read_crtcs(&connection, root).unwrap();

        let restored_status = set(info.mode);
        connection
            .randr_delete_output_mode(output, mode)
            .unwrap()
            .check()
            .unwrap();
        connection
            .randr_destroy_mode(mode)
            .unwrap()
            .check()
            .unwrap();

        assert_eq!(set_status, randr::SetConfig::SUCCESS);
        assert_eq!(restored_status, randr::SetConfig::SUCCESS);
        assert!(announced, "the X server sent no RandR change event");
        assert_eq!(
            frame_pacing(frame, &at_75),
            FramePacing::Crtc {
                crtc: crtc.id,
                period: Duration::from_nanos(13_333_333)
            }
        );
    }

    #[test]
    fn the_refresh_period_of_a_mode_follows_its_dot_clock_and_totals() {
        // 1920x1080 at 60 Hz (CEA-861): 148.5 MHz over 2200 x 1125.
        assert_eq!(
            mode_refresh_period(&mode(148_500_000, 2200, 1125, randr::ModeFlag::default())),
            Some(Duration::from_nanos(16_666_666))
        );
        // 1920x1080 at 144 Hz: 325.08 MHz over 2080 x 1085.
        assert_eq!(
            mode_refresh_period(&mode(325_080_000, 2080, 1085, randr::ModeFlag::default())),
            Some(Duration::from_nanos(6_942_291))
        );
        // A double scan mode draws each line twice, an interlaced mode half of the lines.
        assert_eq!(
            mode_refresh_period(&mode(148_500_000, 2200, 1125, randr::ModeFlag::DOUBLE_SCAN)),
            Some(Duration::from_nanos(33_333_333))
        );
        assert_eq!(
            mode_refresh_period(&mode(74_250_000, 2200, 1125, randr::ModeFlag::INTERLACE)),
            Some(Duration::from_nanos(16_666_666))
        );
    }

    #[test]
    fn a_mode_without_a_dot_clock_or_totals_has_no_refresh_period() {
        assert_eq!(
            mode_refresh_period(&mode(0, 2200, 1125, randr::ModeFlag::default())),
            None
        );
        assert_eq!(
            mode_refresh_period(&mode(148_500_000, 0, 1125, randr::ModeFlag::default())),
            None
        );
        assert_eq!(
            mode_refresh_period(&mode(148_500_000, 2200, 0, randr::ModeFlag::default())),
            None
        );
    }
}
