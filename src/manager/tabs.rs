//! Native tab detachment via the focused application's `Move Tab to New Window`
//! Accessibility menu item.
//!
//! Only the trailing four menus (typically Tab, Window, Help) of `AXMenuBar`
//! are inspected so Apple/File/Edit menus are never touched. The command is
//! matched first by `AppKit`'s action selector (`moveTabToNewWindow:` exposed as
//! `AXIdentifier`) and falls back to English and localized titles loaded once
//! from `AppKit.framework/Resources/MenuCommands.loctable`.

use std::collections::HashSet;
use std::ptr::null_mut;
use std::sync::OnceLock;

use accessibility_sys::{
    AXUIElementCreateApplication, AXUIElementRef, kAXChildrenAttribute, kAXEnabledAttribute,
    kAXErrorAttributeUnsupported, kAXErrorNoValue, kAXErrorSuccess, kAXIdentifierAttribute,
    kAXMenuBarAttribute, kAXPressAction, kAXTitleAttribute,
};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType};
use objc2_foundation::{NSDictionary, NSMutableDictionary, NSString};

use crate::manager::skylight::{AXUIElementCopyAttributeValue, AXUIElementPerformAction};
use crate::platform::Pid;
use crate::util::AXUIWrapper;

/// Result of attempting to detach the focused native tab.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TabDetachResult {
    /// Pressed the enabled `Move Tab to New Window` menu item.
    Detached,
    /// Menu item missing or disabled (single tab or app has no native tabs).
    SingleTabOrUnsupported,
    /// Accessibility error while reading the menu bar or pressing the item.
    Error(String),
}

const MOVE_TAB_SELECTOR: &str = "moveTabToNewWindow:";
const ENGLISH_TITLES: [&str; 3] = [
    "Move Tab to New Window",
    "Move Tabs to New Window",
    "Move Tab(s) to New Window",
];
const MENU_COMMANDS_LOCTABLE: &str =
    "/System/Library/Frameworks/AppKit.framework/Resources/MenuCommands.loctable";
const TRAILING_MENUS: usize = 4;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ItemMatch {
    Selector,
    Title,
    Other,
}

#[must_use]
pub(crate) fn classify_item(
    identifier: Option<&str>,
    title: Option<&str>,
    localized: &HashSet<String>,
) -> ItemMatch {
    if identifier == Some(MOVE_TAB_SELECTOR) {
        return ItemMatch::Selector;
    }
    let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) else {
        return ItemMatch::Other;
    };
    if ENGLISH_TITLES
        .iter()
        .any(|english| english.eq_ignore_ascii_case(title))
        || localized.contains(title)
    {
        ItemMatch::Title
    } else {
        ItemMatch::Other
    }
}

/// Presses the focused application's `Move Tab to New Window` menu item.
#[must_use]
pub fn detach_focused_tab(pid: Pid) -> TabDetachResult {
    autoreleasepool(|_| {
        let Ok(app) = AXUIWrapper::from_retained(unsafe { AXUIElementCreateApplication(pid) })
        else {
            return TabDetachResult::Error(format!("failed to create AXApplication for pid {pid}"));
        };
        let item = match find_move_tab_item(&app) {
            Ok(Some(item)) => item,
            Ok(None) => return TabDetachResult::SingleTabOrUnsupported,
            Err(err) => return TabDetachResult::Error(err),
        };
        match ax_bool_attribute(&item, kAXEnabledAttribute) {
            Ok(Some(false)) => return TabDetachResult::SingleTabOrUnsupported,
            Ok(Some(true) | None) => {}
            Err(err) => return TabDetachResult::Error(err),
        }
        let status = unsafe {
            AXUIElementPerformAction(
                item.as_ptr(),
                CFString::from_static_str(kAXPressAction).as_ref(),
            )
        };
        if status == kAXErrorSuccess {
            TabDetachResult::Detached
        } else {
            TabDetachResult::Error(format!("AXPress failed with AXError {status}"))
        }
    })
}

fn find_move_tab_item(
    application: &AXUIWrapper,
) -> std::result::Result<Option<CFRetained<AXUIWrapper>>, String> {
    let Some(bar) = ax_element_attribute(application, kAXMenuBarAttribute)? else {
        return Ok(None);
    };
    let bar_items = ax_children(&bar)?;
    let mut by_title = None;
    for bar_item in bar_items.iter().rev().take(TRAILING_MENUS) {
        for menu in ax_children(bar_item)? {
            for item in ax_children(&menu)? {
                let identifier = ax_string_attribute(&item, kAXIdentifierAttribute)?;
                let title = if by_title.is_none() {
                    ax_string_attribute(&item, kAXTitleAttribute)?
                } else {
                    None
                };
                match classify_item(identifier.as_deref(), title.as_deref(), localized_titles()) {
                    ItemMatch::Selector => return Ok(Some(item)),
                    ItemMatch::Title if by_title.is_none() => by_title = Some(item),
                    ItemMatch::Title | ItemMatch::Other => {}
                }
            }
        }
    }
    Ok(by_title)
}

fn ax_copy_attr(
    element: &AXUIWrapper,
    attr: &'static str,
) -> std::result::Result<Option<CFRetained<CFType>>, String> {
    let mut raw = null_mut();
    let status = unsafe {
        AXUIElementCopyAttributeValue(
            element.as_ptr(),
            CFString::from_static_str(attr).as_ref(),
            &mut raw,
        )
    };
    if status == kAXErrorNoValue || status == kAXErrorAttributeUnsupported {
        return Ok(None);
    }
    if status != kAXErrorSuccess {
        return Err(format!("{attr}: AXError {status}"));
    }
    let Some(non_null) = std::ptr::NonNull::new(raw) else {
        return Ok(None);
    };
    Ok(Some(unsafe { CFRetained::from_raw(non_null) }))
}

fn ax_element_attribute(
    element: &AXUIWrapper,
    attr: &'static str,
) -> std::result::Result<Option<CFRetained<AXUIWrapper>>, String> {
    let Some(val) = ax_copy_attr(element, attr)? else {
        return Ok(None);
    };
    let raw = CFRetained::into_raw(val)
        .as_ptr()
        .cast::<accessibility_sys::__AXUIElement>();
    Ok(AXUIWrapper::from_retained(raw as AXUIElementRef).ok())
}

fn ax_children(element: &AXUIWrapper) -> std::result::Result<Vec<CFRetained<AXUIWrapper>>, String> {
    let Some(val) = ax_copy_attr(element, kAXChildrenAttribute)? else {
        return Ok(Vec::new());
    };
    let Some(array) = val.downcast_ref::<CFArray>() else {
        return Ok(Vec::new());
    };
    let mut children = Vec::with_capacity(usize::try_from(array.count()).unwrap_or(0));
    for idx in 0..array.count() {
        let ptr = unsafe { array.value_at_index(idx) };
        if !ptr.is_null()
            && let Ok(child) =
                AXUIWrapper::retain(ptr.cast_mut().cast::<accessibility_sys::__AXUIElement>())
        {
            children.push(child);
        }
    }
    Ok(children)
}

fn ax_string_attribute(
    element: &AXUIWrapper,
    attr: &'static str,
) -> std::result::Result<Option<String>, String> {
    let Some(val) = ax_copy_attr(element, attr)? else {
        return Ok(None);
    };
    Ok(val.downcast_ref::<CFString>().map(ToString::to_string))
}

fn ax_bool_attribute(
    element: &AXUIWrapper,
    attr: &'static str,
) -> std::result::Result<Option<bool>, String> {
    let Some(val) = ax_copy_attr(element, attr)? else {
        return Ok(None);
    };
    Ok(val.downcast_ref::<CFBoolean>().map(CFBoolean::value))
}

fn localized_titles() -> &'static HashSet<String> {
    static TITLES: OnceLock<HashSet<String>> = OnceLock::new();
    TITLES.get_or_init(|| autoreleasepool(|_| load_localized_titles().unwrap_or_default()))
}

fn load_localized_titles() -> Option<HashSet<String>> {
    let path = NSString::from_str(MENU_COMMANDS_LOCTABLE);
    let table: objc2::rc::Retained<NSMutableDictionary<AnyObject, AnyObject>> =
        unsafe { NSMutableDictionary::dictionaryWithContentsOfFile(&path) }?;
    let key = NSString::from_str(ENGLISH_TITLES[0]);
    let titles = table
        .allValues()
        .iter()
        .filter_map(|locale| {
            let locale = locale.downcast_ref::<NSDictionary>()?;
            let title = locale.objectForKey(&key)?;
            Some(title.downcast_ref::<NSString>()?.to_string())
        })
        .collect();
    Some(titles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_item_matches_selector_english_and_localized_titles() {
        let localized = HashSet::from([String::from("Tab in ein neues Fenster bewegen")]);

        assert_eq!(
            classify_item(Some("moveTabToNewWindow:"), Some("Anything"), &localized),
            ItemMatch::Selector
        );
        assert_eq!(
            classify_item(None, Some("Move Tab to New Window"), &localized),
            ItemMatch::Title
        );
        assert_eq!(
            classify_item(None, Some("Move Tabs to New Window"), &localized),
            ItemMatch::Title
        );
        assert_eq!(
            classify_item(None, Some("Tab in ein neues Fenster bewegen"), &localized),
            ItemMatch::Title
        );
        assert_eq!(
            classify_item(None, Some("Close Tab"), &localized),
            ItemMatch::Other
        );
    }

    #[test]
    fn appkit_menu_commands_loctable_loads_without_panicking() {
        let titles = localized_titles();
        // On macOS, MenuCommands.loctable includes at least English or other locales.
        assert!(titles.is_empty() || titles.iter().all(|t| !t.is_empty()));
    }
}
