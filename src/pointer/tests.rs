//! The pointer's state when the buttons change under it.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::Duration;

use smithay_client_toolkit::reexports::csd_frame::{
    FrameAction, WindowManagerCapabilities, WindowState,
};

use super::{Location, MouseState};
use crate::buttons::{ButtonKind, Buttons};

fn arranged(left: &str, right: &str) -> Buttons {
    let mut buttons = Buttons::new(Some((left.into(), right.into())));
    buttons.arrange(200, 0.0);
    buttons
}

fn click(mouse: &mut MouseState, at_ms: u64, pressed: bool) -> Option<FrameAction> {
    mouse.click(
        Duration::from_millis(at_ms),
        pressed,
        true,
        &WindowState::empty(),
        &WindowManagerCapabilities::all(),
    )
}

#[test]
fn a_press_across_a_layout_change_activates_nothing() {
    // The rightmost button is Close; then the layout puts Minimize there.
    let before = arranged("", "minimize,maximize,close");
    let mut mouse = MouseState::default();
    let at = (183.0, 17.0);
    mouse.moved(before.find_button(at.0, at.1), at.0, at.1, true);
    assert_eq!(mouse.location, Location::Button(ButtonKind::Close));
    assert!(click(&mut mouse, 0, true).is_none());

    let after = arranged("", "close,maximize,minimize");
    mouse.buttons_changed(&after);
    assert_eq!(mouse.location, Location::Button(ButtonKind::Minimize));
    assert!(
        click(&mut mouse, 10, false).is_none(),
        "the release of a press made on Close must not minimize"
    );

    // The next press and release act on what is under the pointer now.
    assert!(click(&mut mouse, 20, true).is_none());
    assert!(matches!(
        click(&mut mouse, 30, false),
        Some(FrameAction::Minimize)
    ));
}

#[test]
fn the_location_is_found_again_from_the_stored_position() {
    let before = arranged("", "minimize,maximize,close");
    let mut mouse = MouseState::default();
    mouse.moved(before.find_button(183.0, 17.0), 183.0, 17.0, true);
    let after = arranged("close", "");
    mouse.buttons_changed(&after);
    assert_eq!(mouse.location, Location::Head);

    // A pointer over a resize edge is not over the header: its location stays.
    let mut mouse = MouseState::default();
    mouse.moved(Location::Left, 1.0, 50.0, true);
    mouse.buttons_changed(&after);
    assert_eq!(mouse.location, Location::Left);
}
