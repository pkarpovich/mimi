use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::sel;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

fn item(mtm: MainThreadMarker, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
    // SAFETY: a fresh NSMenuItem with a standard responder-chain action and no target.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key),
        )
    }
}

fn submenu(
    mtm: MainThreadMarker,
    title: &str,
    items: &[Retained<NSMenuItem>],
) -> Retained<NSMenuItem> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    for entry in items {
        menu.addItem(entry);
    }
    let holder = NSMenuItem::new(mtm);
    holder.setSubmenu(Some(&menu));
    holder
}

/// install gives the process the menu bar a meeting window needs: closing it, and the edit
/// shortcuts, without which a sign-in form takes neither copy nor paste. Off the main thread it
/// does nothing.
pub fn install(name: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let bar = NSMenu::new(mtm);
    bar.addItem(&submenu(
        mtm,
        name,
        &[item(mtm, "Close Window", sel!(performClose:), "w")],
    ));
    bar.addItem(&submenu(
        mtm,
        "Edit",
        &[
            item(mtm, "Undo", sel!(undo:), "z"),
            item(mtm, "Redo", sel!(redo:), "Z"),
            item(mtm, "Cut", sel!(cut:), "x"),
            item(mtm, "Copy", sel!(copy:), "c"),
            item(mtm, "Paste", sel!(paste:), "v"),
            item(mtm, "Select All", sel!(selectAll:), "a"),
        ],
    ));
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
}
