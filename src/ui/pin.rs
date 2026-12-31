use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Once;
use std::sync::atomic::{AtomicPtr, Ordering};

use block2::RcBlock;
use gpui::Window;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Bool, Imp, ProtocolObject, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationDidBecomeActiveNotification, NSFloatingWindowLevel,
    NSNormalWindowLevel, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};
use raw_window_handle::RawWindowHandle;

type ReopenImp = extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool;

static ORIG_REOPEN_IMP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static INSTALL_REOPEN_HOOK: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecallTrigger {
    AppBecameActive,
    DockReopen,
    ExternalActivate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowRecallState {
    pub always_on_top: bool,
    pub is_fullscreen: bool,
    pub is_miniaturized: bool,
    pub is_on_active_space: bool,
    pub has_modal_or_sheet: bool,
    pub trigger: RecallTrigger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecallAction {
    None,
    DeminiaturizeAndFront,
    MoveToActiveSpaceAndFront,
    OrderFrontOnly,
}

struct PinState {
    window: Weak<NSWindow>,
    always_on_top: bool,
    _active_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

thread_local! {
    static PIN_STATE: RefCell<Option<PinState>> = const { RefCell::new(None) };
}

pub(crate) fn collection_behavior_for_pin(
    current: NSWindowCollectionBehavior,
    enabled: bool,
) -> NSWindowCollectionBehavior {
    let mut behavior = current;
    if enabled {
        // `CanJoinAllSpaces` and `MoveToActiveSpace` are mutually exclusive in AppKit.
        behavior.remove(NSWindowCollectionBehavior::CanJoinAllSpaces);
        behavior.insert(NSWindowCollectionBehavior::MoveToActiveSpace);
    } else {
        behavior.remove(NSWindowCollectionBehavior::MoveToActiveSpace);
    }
    behavior
}

pub(crate) fn decide_recall_action(state: WindowRecallState) -> RecallAction {
    if !state.always_on_top || state.is_fullscreen {
        return RecallAction::None;
    }
    if state.is_miniaturized {
        return RecallAction::DeminiaturizeAndFront;
    }
    if !state.is_on_active_space {
        if state.has_modal_or_sheet {
            return RecallAction::OrderFrontOnly;
        }
        return RecallAction::MoveToActiveSpaceAndFront;
    }
    match state.trigger {
        RecallTrigger::AppBecameActive => RecallAction::None,
        RecallTrigger::DockReopen | RecallTrigger::ExternalActivate => {
            if state.has_modal_or_sheet {
                RecallAction::None
            } else {
                RecallAction::OrderFrontOnly
            }
        }
    }
}

fn ns_window_from_gpui(window: &Window) -> Option<Retained<NSWindow>> {
    let handle = raw_window_handle::HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: `AppKitWindowHandle::ns_view` points to the live `NSView` owned by
    // `window`, and GPUI invokes window callbacks on the macOS main thread.
    unsafe { appkit.ns_view.cast::<NSView>().as_ref().window() }
}

fn apply_window_pin_attributes(ns_window: &NSWindow, enabled: bool) {
    let level = if enabled {
        NSFloatingWindowLevel
    } else {
        NSNormalWindowLevel
    };
    ns_window.setLevel(level);
    let behavior = collection_behavior_for_pin(ns_window.collectionBehavior(), enabled);
    ns_window.setCollectionBehavior(behavior);
}

/// Apply the initial pin state to the window and register macOS activation/Dock reopen hooks
/// so a pinned window is pulled onto the currently active Space when reactivated.
pub fn install(window: &Window, always_on_top: bool) {
    let Some(ns_window) = ns_window_from_gpui(window) else {
        return;
    };
    apply_window_pin_attributes(&ns_window, always_on_top);

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    install_reopen_hook(&app);

    let observer_block = RcBlock::new(|_note: NonNull<NSNotification>| {
        recall_pinned_window(RecallTrigger::AppBecameActive);
    });
    let active_observer = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidBecomeActiveNotification),
            None,
            None,
            &observer_block,
        )
    };

    let weak_window = Weak::from_retained(&ns_window);
    PIN_STATE.with(|slot| {
        if let Some(prev) = slot.borrow_mut().replace(PinState {
            window: weak_window,
            always_on_top,
            _active_observer: active_observer,
        }) {
            unsafe {
                NSNotificationCenter::defaultCenter()
                    .removeObserver(ProtocolObject::as_ref(&*prev._active_observer));
            }
        }
    });
}

/// Update pin state when the user toggles Always-on-Top.
pub fn set_always_on_top(window: &Window, enabled: bool) {
    let Some(ns_window) = ns_window_from_gpui(window) else {
        return;
    };
    apply_window_pin_attributes(&ns_window, enabled);
    PIN_STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.always_on_top = enabled;
        }
    });
}

/// Recall a pinned window onto the active Space when another instance asks us to activate.
pub fn recall_external_activate() {
    recall_pinned_window(RecallTrigger::ExternalActivate);
}

fn recall_pinned_window(trigger: RecallTrigger) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    // Extract the weak window + flag and release the RefCell borrow before invoking
    // any AppKit methods that might re-entrantly post notifications.
    let target = PIN_STATE.with(|slot| {
        let Ok(guard) = slot.try_borrow() else {
            return None;
        };
        let state = guard.as_ref()?;
        Some((state.window.load()?, state.always_on_top))
    });
    let Some((ns_window, always_on_top)) = target else {
        return false;
    };

    let app = NSApplication::sharedApplication(mtm);
    let state = WindowRecallState {
        always_on_top,
        is_fullscreen: ns_window
            .styleMask()
            .contains(NSWindowStyleMask::FullScreen),
        is_miniaturized: ns_window.isMiniaturized(),
        is_on_active_space: ns_window.isOnActiveSpace(),
        has_modal_or_sheet: ns_window.attachedSheet().is_some() || app.modalWindow().is_some(),
        trigger,
    };

    match decide_recall_action(state) {
        RecallAction::None => false,
        RecallAction::DeminiaturizeAndFront => {
            apply_window_pin_attributes(&ns_window, true);
            ns_window.deminiaturize(None);
            ns_window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            true
        }
        RecallAction::MoveToActiveSpaceAndFront => {
            apply_window_pin_attributes(&ns_window, true);
            // Floating-level windows are ignored by macOS's default Dock Space-switching
            // and can remain stranded on another Space even when `makeKeyAndOrderFront:`
            // is called. Ordering out while the window is off the active Space (zero
            // flicker) and immediately ordering front with `MoveToActiveSpace` forces
            // AppKit to place it onto the currently active Space.
            ns_window.orderOut(None);
            if let Some(view) = ns_window.contentView() {
                view.setNeedsDisplay(true);
            }
            ns_window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            true
        }
        RecallAction::OrderFrontOnly => {
            ns_window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            false
        }
    }
}

fn install_reopen_hook(app: &NSApplication) {
    INSTALL_REOPEN_HOOK.call_once(|| {
        let Some(delegate) = app.delegate() else {
            return;
        };
        let delegate_obj: &AnyObject = ProtocolObject::as_ref(&*delegate);
        let cls = delegate_obj.class();
        let selector = sel!(applicationShouldHandleReopen:hasVisibleWindows:);
        // SAFETY: Runs once on the macOS main thread after GPUI has installed its
        // `GPUIApplicationDelegate`. We record the existing IMP before replacing it so
        // `hooked_should_handle_reopen` always forwards to GPUI's original implementation
        // with the exact same Objective-C signature.
        unsafe {
            let method = objc2::ffi::class_getInstanceMethod(cls, selector);
            if method.is_null() {
                return;
            }
            if let Some(orig) = objc2::ffi::method_getImplementation(method) {
                ORIG_REOPEN_IMP.store(orig as *mut c_void, Ordering::Release);
            }
            let new_imp: Imp = std::mem::transmute(hooked_should_handle_reopen as ReopenImp);
            let _ = objc2::ffi::method_setImplementation(method, new_imp);
        }
    });
}

extern "C-unwind" fn hooked_should_handle_reopen(
    this: *mut AnyObject,
    sel: Sel,
    app: *mut AnyObject,
    has_visible_windows: Bool,
) -> Bool {
    let orig_ptr = ORIG_REOPEN_IMP.load(Ordering::Acquire);
    let orig_result = if !orig_ptr.is_null() {
        // SAFETY: `ORIG_REOPEN_IMP` holds the original `applicationShouldHandleReopen:hasVisibleWindows:`
        // IMP obtained from `GPUIApplicationDelegate`, which has signature `ReopenImp`.
        let orig: ReopenImp = unsafe { std::mem::transmute(orig_ptr) };
        orig(this, sel, app, has_visible_windows)
    } else {
        Bool::YES
    };
    if recall_pinned_window(RecallTrigger::DockReopen) {
        // We already moved/deminiaturized the pinned window onto the active Space;
        // tell AppKit not to run additional default reopen space-switching.
        Bool::NO
    } else {
        orig_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_sets_move_to_active_space_and_clears_can_join_all_spaces() {
        let initial = NSWindowCollectionBehavior::Managed
            | NSWindowCollectionBehavior::CanJoinAllSpaces;
        let pinned = collection_behavior_for_pin(initial, true);
        assert!(pinned.contains(NSWindowCollectionBehavior::MoveToActiveSpace));
        assert!(pinned.contains(NSWindowCollectionBehavior::Managed));
        assert!(!pinned.contains(NSWindowCollectionBehavior::CanJoinAllSpaces));

        let unpinned = collection_behavior_for_pin(pinned, false);
        assert!(!unpinned.contains(NSWindowCollectionBehavior::MoveToActiveSpace));
        assert!(unpinned.contains(NSWindowCollectionBehavior::Managed));
    }

    #[test]
    fn unpinned_window_never_triggers_recall() {
        for trigger in [
            RecallTrigger::AppBecameActive,
            RecallTrigger::DockReopen,
            RecallTrigger::ExternalActivate,
        ] {
            let action = decide_recall_action(WindowRecallState {
                always_on_top: false,
                is_fullscreen: false,
                is_miniaturized: false,
                is_on_active_space: false,
                has_modal_or_sheet: false,
                trigger,
            });
            assert_eq!(action, RecallAction::None);
        }
    }

    #[test]
    fn pinned_window_on_other_space_moves_to_active_space() {
        for trigger in [
            RecallTrigger::AppBecameActive,
            RecallTrigger::DockReopen,
            RecallTrigger::ExternalActivate,
        ] {
            let action = decide_recall_action(WindowRecallState {
                always_on_top: true,
                is_fullscreen: false,
                is_miniaturized: false,
                is_on_active_space: false,
                has_modal_or_sheet: false,
                trigger,
            });
            assert_eq!(action, RecallAction::MoveToActiveSpaceAndFront);
        }
    }

    #[test]
    fn pinned_window_already_on_active_space_avoids_order_out() {
        let on_activate = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: false,
            is_miniaturized: false,
            is_on_active_space: true,
            has_modal_or_sheet: false,
            trigger: RecallTrigger::AppBecameActive,
        });
        assert_eq!(on_activate, RecallAction::None);

        let on_dock = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: false,
            is_miniaturized: false,
            is_on_active_space: true,
            has_modal_or_sheet: false,
            trigger: RecallTrigger::DockReopen,
        });
        assert_eq!(on_dock, RecallAction::OrderFrontOnly);
    }

    #[test]
    fn pinned_minimized_window_deminiaturizes_to_active_space() {
        let action = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: false,
            is_miniaturized: true,
            is_on_active_space: false,
            has_modal_or_sheet: false,
            trigger: RecallTrigger::DockReopen,
        });
        assert_eq!(action, RecallAction::DeminiaturizeAndFront);
    }

    #[test]
    fn pinned_window_with_modal_or_fullscreen_skips_order_out() {
        let fullscreen = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: true,
            is_miniaturized: false,
            is_on_active_space: false,
            has_modal_or_sheet: false,
            trigger: RecallTrigger::DockReopen,
        });
        assert_eq!(fullscreen, RecallAction::None);

        let modal_off_space = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: false,
            is_miniaturized: false,
            is_on_active_space: false,
            has_modal_or_sheet: true,
            trigger: RecallTrigger::DockReopen,
        });
        assert_eq!(modal_off_space, RecallAction::OrderFrontOnly);

        let modal_on_space = decide_recall_action(WindowRecallState {
            always_on_top: true,
            is_fullscreen: false,
            is_miniaturized: false,
            is_on_active_space: true,
            has_modal_or_sheet: true,
            trigger: RecallTrigger::DockReopen,
        });
        assert_eq!(modal_on_space, RecallAction::None);
    }
}
