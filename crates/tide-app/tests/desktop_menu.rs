//! Focused desktop-menu check: cargo test -p tide-app --test desktop_menu
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Clipboard, Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

slint::slint! {
    import { DesktopMenu } from "../ui/desktop-menu.slint";
    import { App, EditableInput } from "../ui/common.slint";
    export { App }
    export component MenuFixture inherits Window {
        preferred-width: 1000px;
        preferred-height: 620px;
        out property <string> input-text <=> field.text;
        callback focus-input();
        focus-input => { field.focus(); }
        MenuBar {
            visible: App.native-menu;
            Menu {
                title: "Playback";
                MenuItem { title: "Play"; shortcut: @keys(Control + P); activated => { App.toggle-play(); } }
            }
        }
        field := EditableInput {
            x: 40px; y: 120px; width: 400px; height: 40px;
            text: "Search music";
        }
        DesktopMenu { width: parent.width; available-height: parent.height - 52px; }
    }
}

struct Backend {
    window: Rc<MinimalSoftwareWindow>,
    clipboard: RefCell<String>,
}
impl Platform for Backend {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn set_clipboard_text(&self, text: &str, _: Clipboard) {
        *self.clipboard.borrow_mut() = text.into();
    }
    fn clipboard_text(&self, _: Clipboard) -> Option<String> {
        Some(self.clipboard.borrow().clone())
    }
}
fn click(w: &slint::Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    w.dispatch_event(WindowEvent::PointerMoved { position });
    w.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    w.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    slint::platform::update_timers_and_animations();
}
fn key(w: &slint::Window, key: Key) {
    w.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    w.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    slint::platform::update_timers_and_animations();
}
// The logo at the left end of the 256px menu-bar capsule (1000px window).
fn open(w: &slint::Window) {
    click(w, 500. - 111., 20.);
}

#[test]
fn logo_menu_preserves_commands_edit_focus_and_shortcuts() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Backend {
        window: window.clone(),
        clipboard: Default::default(),
    }))
    .unwrap();
    let ui = MenuFixture::new().unwrap();
    let app = ui.global::<App>();
    app.set_native_menu(false);
    app.set_logged_in(true);
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1000, 620));

    let closed = Rc::new(Cell::new(0));
    app.on_close_window({
        let n = closed.clone();
        move || n.set(n.get() + 1)
    });
    open(&window);
    assert!(app.get_command_menu_open());
    key(&window, Key::Return);
    assert_eq!(closed.get(), 1, "Enter runs File → Close Window");
    assert!(!app.get_command_menu_open());

    app.set_zoom_percent(200);
    let zoomed = Rc::new(Cell::new(0));
    app.on_zoom_out({
        let n = zoomed.clone();
        move || n.set(n.get() + 1)
    });
    open(&window);
    for _ in 0..3 {
        key(&window, Key::RightArrow);
    }
    key(&window, Key::Return);
    assert_eq!(zoomed.get(), 1, "Keyboard skips disabled Zoom In at 200%");

    ui.invoke_focus_input();
    app.set_click_x(500.);
    app.set_click_y(20.);
    app.set_click_seq(1);
    open(&window);
    key(&window, Key::RightArrow); // File → Edit
    key(&window, Key::UpArrow); // Undo → Select All
    key(&window, Key::Return);
    window.dispatch_event(WindowEvent::KeyPressed {
        text: "replacement".into(),
    });
    assert_eq!(
        ui.get_input_text(),
        "replacement",
        "Edit restores the field's focus"
    );

    open(&window);
    key(&window, Key::Escape);
    assert!(!app.get_command_menu_open());
    open(&window);
    click(&window, 10., 200.);
    assert!(!app.get_command_menu_open());

    let played = Rc::new(Cell::new(0));
    app.on_toggle_play({
        let n = played.clone();
        move || n.set(n.get() + 1)
    });
    let modifier = Key::Control;
    window.dispatch_event(WindowEvent::KeyPressed {
        text: modifier.into(),
    });
    window.dispatch_event(WindowEvent::KeyPressed { text: "p".into() });
    window.dispatch_event(WindowEvent::KeyReleased { text: "p".into() });
    window.dispatch_event(WindowEvent::KeyReleased {
        text: modifier.into(),
    });
    assert_eq!(
        played.get(),
        1,
        "Hidden native menu keeps its shortcut registry"
    );

    window.set_size(PhysicalSize::new(320, 620));
    click(&window, 160. - 111., 20.);
    assert!(
        app.get_command_menu_open(),
        "Menu bar remains centered at 320px"
    );
    key(&window, Key::Escape);
}
