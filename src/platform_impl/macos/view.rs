#![allow(clippy::unnecessary_cast)]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::rc::Rc;

use objc2::rc::{Retained, WeakId};
use objc2::runtime::{AnyObject, Sel};
use objc2::{declare_class, msg_send_id, mutability, sel, ClassType, DeclaredClass};
use objc2_app_kit::{
    NSApplication, NSCursor, NSEvent, NSEventPhase, NSResponder, NSTextInputClient,
    NSTrackingRectTag, NSView, NSViewFrameDidChangeNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSAttributedString, NSAttributedStringKey, NSCopying,
    NSMutableAttributedString, NSNotFound, NSNotificationCenter, NSObject, NSObjectProtocol,
    NSPoint, NSRange, NSRect, NSSize, NSString, NSUInteger,
};

use super::app_state::ApplicationDelegate;
use super::cursor::{default_cursor, invisible_cursor};
use super::event::{
    code_to_key, code_to_location, create_key_event, event_mods, lalt_pressed, ralt_pressed,
    scancode_to_physicalkey, KeyEventExtra,
};
use super::window::WinitWindow;
use super::DEVICE_ID;
use crate::dpi::{LogicalPosition, LogicalSize};
use crate::event::{
    DeviceEvent, ElementState, Ime, KeyEvent, Modifiers, MouseButton, MouseScrollDelta, TouchPhase,
    WindowEvent,
};
use crate::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey};
use crate::platform::macos::{MacOSImeQuery, MacOSImeReplacement, MacOSNativeInput, MacOSNativeInputOrigin, OptionAsAlt};
use super::ime_query::bytes as query_bytes;

#[derive(Debug)]
struct CursorState {
    visible: bool,
    cursor: Retained<NSCursor>,
}

impl Default for CursorState {
    fn default() -> Self {
        Self { visible: true, cursor: default_cursor() }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, Default)]
enum ImeState {
    #[default]
    /// The IME events are disabled, so only `ReceivedCharacter` is being sent to the user.
    Disabled,

    /// The ground state of enabled IME input. It means that both Preedit and regular keyboard
    /// input could be start from it.
    Ground,

    /// The IME is in preedit.
    Preedit,

    /// The text was just committed, so the next input from the keyboard must be ignored.
    Committed,
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct ModLocationMask: u8 {
        const LEFT     = 0b0001;
        const RIGHT    = 0b0010;
    }
}
impl ModLocationMask {
    fn from_location(loc: KeyLocation) -> ModLocationMask {
        match loc {
            KeyLocation::Left => ModLocationMask::LEFT,
            KeyLocation::Right => ModLocationMask::RIGHT,
            _ => unreachable!(),
        }
    }
}

fn key_to_modifier(key: &Key) -> Option<ModifiersState> {
    match key {
        Key::Named(NamedKey::Alt) => Some(ModifiersState::ALT),
        Key::Named(NamedKey::Control) => Some(ModifiersState::CONTROL),
        Key::Named(NamedKey::Super) => Some(ModifiersState::SUPER),
        Key::Named(NamedKey::Shift) => Some(ModifiersState::SHIFT),
        _ => None,
    }
}

fn get_right_modifier_code(key: &Key) -> KeyCode {
    match key {
        Key::Named(NamedKey::Alt) => KeyCode::AltRight,
        Key::Named(NamedKey::Control) => KeyCode::ControlRight,
        Key::Named(NamedKey::Shift) => KeyCode::ShiftRight,
        Key::Named(NamedKey::Super) => KeyCode::SuperRight,
        _ => unreachable!(),
    }
}

fn get_left_modifier_code(key: &Key) -> KeyCode {
    match key {
        Key::Named(NamedKey::Alt) => KeyCode::AltLeft,
        Key::Named(NamedKey::Control) => KeyCode::ControlLeft,
        Key::Named(NamedKey::Shift) => KeyCode::ShiftLeft,
        Key::Named(NamedKey::Super) => KeyCode::SuperLeft,
        _ => unreachable!(),
    }
}

/// Actual marked-text offsets before the application adopts its next layout.
/// Text itself remains in the original Winit marked_text.
#[derive(Clone, Copy, Debug)]
struct PendingImeMark {
    replaced: NSRange,
    selected: NSRange,
    length: usize,
}

#[derive(Debug)]
struct InterpretingKey {
    event: Retained<NSEvent>,
    refused_replacement: bool,
}

#[derive(Debug)]
pub struct ViewState {
    /// Strong reference to the global application state.
    app_delegate: Retained<ApplicationDelegate>,
    native_window_lifetime: u64,

    cursor_state: RefCell<CursorState>,
    ime_position: Cell<NSPoint>,
    ime_size: Cell<NSSize>,
    modifiers: Cell<Modifiers>,
    phys_modifiers: RefCell<HashMap<Key, ModLocationMask>>,
    tracking_rect: Cell<Option<NSTrackingRectTag>>,
    ime_state: Cell<ImeState>,
    input_source: RefCell<String>,

    /// True iff the application wants IME events.
    ///
    /// Can be set using `set_ime_allowed`
    ime_allowed: Cell<bool>,
    ime_context: Cell<Option<crate::platform::macos::MacOSImeContext>>,
    ime_query: RefCell<Option<MacOSImeQuery>>,
    pending_ime_mark: Cell<Option<PendingImeMark>>,
    interpreting_ime: Cell<bool>,
    // Only the actual dynamic interpretKeyEvents call lends this event.
    // No native callback text is matched against a later input delivery.
    interpreting_key: RefCell<Option<InterpretingKey>>,
    pending_ime_clear: Cell<bool>,
    discarding_ime: Cell<bool>,

    /// True if the current key event should be forwarded
    /// to the application, even during IME
    forward_key_to_app: Cell<bool>,

    marked_text: RefCell<Retained<NSMutableAttributedString>>,
    accepts_first_mouse: bool,

    // Weak reference because the window keeps a strong reference to the view
    _ns_window: WeakId<WinitWindow>,

    /// The state of the `Option` as `Alt`.
    option_as_alt: Cell<OptionAsAlt>,
}

declare_class!(
    pub(super) struct WinitView;

    unsafe impl ClassType for WinitView {
        #[inherits(NSResponder, NSObject)]
        type Super = NSView;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitView";
    }

    impl DeclaredClass for WinitView {
        type Ivars = ViewState;
    }

    unsafe impl WinitView {
        #[method(isFlipped)]
        fn is_flipped(&self) -> bool {
            // `winit` uses the upper-left corner as the origin.
            true
        }

        #[method(viewDidMoveToWindow)]
        fn view_did_move_to_window(&self) {
            trace_scope!("viewDidMoveToWindow");
            if let Some(tracking_rect) = self.ivars().tracking_rect.take() {
                self.removeTrackingRect(tracking_rect);
            }

            let rect = self.frame();
            let tracking_rect = unsafe {
                self.addTrackingRect_owner_userData_assumeInside(rect, self, ptr::null_mut(), false)
            };
            assert_ne!(tracking_rect, 0, "failed adding tracking rect");
            self.ivars().tracking_rect.set(Some(tracking_rect));
        }

        #[method(frameDidChange:)]
        fn frame_did_change(&self, _event: &NSEvent) {
            trace_scope!("frameDidChange:");
            if let Some(tracking_rect) = self.ivars().tracking_rect.take() {
                self.removeTrackingRect(tracking_rect);
            }

            let rect = self.frame();
            let tracking_rect = unsafe {
                self.addTrackingRect_owner_userData_assumeInside(rect, self, ptr::null_mut(), false)
            };
            assert_ne!(tracking_rect, 0, "failed adding tracking rect");
            self.ivars().tracking_rect.set(Some(tracking_rect));

            // Emit resize event here rather than from windowDidResize because:
            // 1. When a new window is created as a tab, the frame size may change without a window resize occurring.
            // 2. Even when a window resize does occur on a new tabbed window, it contains the wrong size (includes tab height).
            let logical_size = LogicalSize::new(rect.size.width as f64, rect.size.height as f64);
            let size = logical_size.to_physical::<u32>(self.scale_factor());
            self.queue_event(WindowEvent::Resized(size));
        }

        #[method(drawRect:)]
        fn draw_rect(&self, _rect: NSRect) {
            trace_scope!("drawRect:");

            // It's a workaround for https://github.com/rust-windowing/winit/issues/2640, don't replace with `self.window_id()`.
            if let Some(window) = self.ivars()._ns_window.load() {
                self.ivars().app_delegate.handle_redraw(window.id());
            }

            // This is a direct subclass of NSView, no need to call superclass' drawRect:
        }

        #[method(acceptsFirstResponder)]
        fn accepts_first_responder(&self) -> bool {
            trace_scope!("acceptsFirstResponder");
            true
        }

        // This is necessary to prevent a beefy terminal error on MacBook Pros:
        // IMKInputSession [0x7fc573576ff0 presentFunctionRowItemTextInputViewWithEndpoint:completionHandler:] : [self textInputContext]=0x7fc573558e10 *NO* NSRemoteViewController to client, NSError=Error Domain=NSCocoaErrorDomain Code=4099 "The connection from pid 0 was invalidated from this process." UserInfo={NSDebugDescription=The connection from pid 0 was invalidated from this process.}, com.apple.inputmethod.EmojiFunctionRowItem
        // TODO: Add an API extension for using `NSTouchBar`
        #[method_id(touchBar)]
        fn touch_bar(&self) -> Option<Retained<NSObject>> {
            trace_scope!("touchBar");
            None
        }

        #[method(resetCursorRects)]
        fn reset_cursor_rects(&self) {
            trace_scope!("resetCursorRects");
            let bounds = self.bounds();
            let cursor_state = self.ivars().cursor_state.borrow();
            // We correctly invoke `addCursorRect` only from inside `resetCursorRects`
            if cursor_state.visible {
                self.addCursorRect_cursor(bounds, &cursor_state.cursor);
            } else {
                self.addCursorRect_cursor(bounds, &invisible_cursor());
            }
        }
    }

    unsafe impl NSTextInputClient for WinitView {
        #[method(hasMarkedText)]
        fn has_marked_text(&self) -> bool {
            trace_scope!("hasMarkedText");
            self.ivars().marked_text.borrow().length() > 0
        }

        #[method(markedRange)]
        fn marked_range(&self) -> NSRange {
            trace_scope!("markedRange");
            let length = self.ivars().marked_text.borrow().length();
            if length == 0 {
                return not_found();
            }
            if let Some(mark) = self.ivars().pending_ime_mark.get() {
                return NSRange::new(mark.replaced.location, length);
            }
            if let Some(query) = self.ivars().ime_query.borrow().as_ref() {
                return query.marked.clone().map(ns_range).unwrap_or_else(not_found);
            }
            if self.ivars().ime_context.get().is_some() {
                not_found()
            } else {
                NSRange::new(0, length)
            }
        }

        #[method(selectedRange)]
        fn selected_range(&self) -> NSRange {
            trace_scope!("selectedRange");
            if self.ivars().pending_ime_clear.get() {
                return not_found();
            }
            if let Some(mark) = self.ivars().pending_ime_mark.get() {
                return mark.selected;
            }
            self.ivars().ime_query.borrow().as_ref()
                .map(|query| ns_range(query.selected_range()))
                .unwrap_or_else(not_found)
        }

        #[method(setMarkedText:selectedRange:replacementRange:)]
        fn set_marked_text(
            &self,
            string: &NSObject,
            selected_range: NSRange,
            replacement_range: NSRange,
        ) {
            trace_scope!("setMarkedText:selectedRange:replacementRange:");
            if self.ivars().discarding_ime.get() { return; }
            let Some(replacement) = self.qualified_ime_replacement(replacement_range) else {
                return;
            };
            let had_marked = unsafe { self.hasMarkedText() };

            // SAFETY: This method is guaranteed to get either a `NSString` or a `NSAttributedString`.
            let (marked_text, string) = if string.is_kind_of::<NSAttributedString>() {
                let string: *const NSObject = string;
                let string: *const NSAttributedString = string.cast();
                let string = unsafe { &*string };
                (
                    NSMutableAttributedString::from_attributed_nsstring(string),
                    string.string(),
                )
            } else {
                let string: *const NSObject = string;
                let string: *const NSString = string.cast();
                let string = unsafe { &*string };
                (
                    NSMutableAttributedString::from_nsstring(string),
                    string.copy(),
                )
            };

            self.observe_native_mark(
                string.length(), selected_range,
                if replacement.is_some() { replacement_range } else { not_found() },
            );
            // Update marked text.
            *self.ivars().marked_text.borrow_mut() = marked_text;

            // Notify IME is active if application still doesn't know it.
            if self.ivars().ime_state.get() == ImeState::Disabled {
                *self.ivars().input_source.borrow_mut() = self.current_input_source();
                self.queue_ime_event(Ime::Enabled, None);
            }

            if unsafe { self.hasMarkedText() } {
                self.ivars().ime_state.set(ImeState::Preedit);
            } else {
                // In case the preedit was cleared, set IME into the Ground state.
                self.ivars().ime_state.set(ImeState::Ground);
            }

            let cursor_range = if string.is_empty() {
                // An empty string basically means that there's no preedit, so indicate that by
                // sending a `None` cursor range.
                None
            } else {
                // Clamp to string length to avoid NSRangeException from out-of-bounds
                // indices sent by macOS IME (e.g. native Pinyin, see
                // https://github.com/alacritty/alacritty/issues/8791).
                let len = string.length();
                let location = selected_range.location.min(len);
                let end = selected_range.end().min(len);
                // Convert the selected range from UTF-16 indices to UTF-8 indices.
                let sub_string_a = unsafe { string.substringToIndex(location) };
                let sub_string_b = unsafe { string.substringToIndex(end) };
                let lowerbound_utf8 = sub_string_a.len();
                let upperbound_utf8 = sub_string_b.len();
                Some((lowerbound_utf8, upperbound_utf8))
            };

            // Send WindowEvent for updating marked text
            if string.is_empty() && (had_marked || self.ivars().pending_ime_clear.get()) {
                self.ivars().pending_ime_clear.set(true);
                if !self.ivars().interpreting_ime.get() {
                    self.finish_ime_clear();
                }
            } else {
                self.ivars().pending_ime_clear.set(false);
                self.queue_ime_event_with_replacement(
                    Ime::Preedit(string.to_string(), cursor_range), None, replacement,
                );
            }
        }

        #[method(unmarkText)]
        fn unmark_text(&self) {
            trace_scope!("unmarkText");
            if self.ivars().discarding_ime.get() { return; }
            let had_marked = unsafe { self.hasMarkedText() };
            *self.ivars().marked_text.borrow_mut() = NSMutableAttributedString::new();
            if had_marked {
                self.ivars().pending_ime_clear.set(true);
            }
            self.discard_platform_ime();
            if self.is_ime_enabled() {
                self.ivars().ime_state.set(ImeState::Ground);
            }
            if !self.ivars().interpreting_ime.get() {
                self.finish_ime_clear();
            }
        }

        #[method_id(validAttributesForMarkedText)]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            trace_scope!("validAttributesForMarkedText");
            NSArray::new()
        }

        #[method_id(attributedSubstringForProposedRange:actualRange:)]
        fn attributed_substring_for_proposed_range(
            &self,
            range: NSRange,
            actual_range: *mut NSRange,
        ) -> Option<Retained<NSAttributedString>> {
            trace_scope!("attributedSubstringForProposedRange:actualRange:");
            // SAFETY: AppKit supplies an optional writable NSRange.
            unsafe { write_range(actual_range, not_found()) };
            let result = (|| {
                if self.ivars().pending_ime_clear.get() {
                    return None;
                }
                let range = rust_range(range)?;
                let query = self.ivars().ime_query.borrow();
                let query = query.as_ref()?;
                let text = if let Some(mark) = self.ivars().pending_ime_mark.get() {
                    // The original marked state overlays the adopted text only
                    // until the application adopts its next actual frame.
                    let mut text = query.text.clone();
                    let replacement = query_bytes(&text, rust_range(mark.replaced)?)?;
                    text.replace_range(
                        replacement,
                        &self.ivars().marked_text.borrow().string().to_string(),
                    );
                    text.get(query_bytes(&text, range.clone())?)?.to_owned()
                } else {
                    query.substring(range.clone())?.to_owned()
                };
                Some((text, ns_range(range)))
            })();
            result.map(|(text, range)| {
                // SAFETY: Same optional out parameter; only success writes it.
                unsafe { write_range(actual_range, range) };
                NSAttributedString::from_nsstring(&NSString::from_str(&text))
            })
        }
        #[method(characterIndexForPoint:)]
        fn character_index_for_point(&self, point: NSPoint) -> NSUInteger {
            trace_scope!("characterIndexForPoint:");
            if self.ivars().ime_context.get().is_none() {
                return 0;
            }
            if self.ivars().pending_ime_clear.get() || self.ivars().pending_ime_mark.get().is_some() {
                return NSNotFound as NSUInteger;
            }
            let point = self.convertPoint_fromView(self.window().convertPointFromScreen(point), None);
            self.ivars().ime_query.borrow().as_ref()
                .and_then(|query| query.hit_test([point.x, point.y]))
                .unwrap_or(NSNotFound as NSUInteger)
        }

        #[method(firstRectForCharacterRange:actualRange:)]
        fn first_rect_for_character_range(
            &self,
            range: NSRange,
            actual_range: *mut NSRange,
        ) -> NSRect {
            trace_scope!("firstRectForCharacterRange:actualRange:");
            // SAFETY: AppKit supplies an optional writable NSRange.
            unsafe { write_range(actual_range, not_found()) };
            let rect = {
                let query = self.ivars().ime_query.borrow();
                if let Some(query) = query.as_ref() {
                    if !self.ivars().pending_ime_clear.get() && self.ivars().pending_ime_mark.get().is_none() {
                        let Some((actual, [x0, y0, x1, y1])) =
                            rust_range(range).and_then(|range| query.first_rect(range))
                        else {
                            return NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.));
                        };
                        // SAFETY: Same optional out parameter, only actual layout writes it.
                        unsafe { write_range(actual_range, ns_range(actual)) };
                        NSRect::new(NSPoint::new(x0, y0), NSSize::new(x1 - x0, y1 - y0))
                    } else {
                        // The actual candidate position remains available, but
                        // the pending mark has not acquired its new layout.
                        NSRect::new(self.ivars().ime_position.get(), self.ivars().ime_size.get())
                    }
                } else {
                    NSRect::new(self.ivars().ime_position.get(), self.ivars().ime_size.get())
                }
            };
            self.window().convertRectToScreen(self.convertRect_toView(rect, None))
        }

        #[method(insertText:replacementRange:)]
        fn insert_text(&self, string: &NSObject, replacement_range: NSRange) {
            trace_scope!("insertText:replacementRange:");
            if self.ivars().discarding_ime.get() { return; }
            let Some(replacement) = self.qualified_ime_replacement(replacement_range) else {
                return;
            };

            // SAFETY: This method is guaranteed to get either a `NSString` or a `NSAttributedString`.
            let string = if string.is_kind_of::<NSAttributedString>() {
                let string: *const NSObject = string;
                let string: *const NSAttributedString = string.cast();
                unsafe { &*string }.string().to_string()
            } else {
                let string: *const NSObject = string;
                let string: *const NSString = string.cast();
                unsafe { &*string }.to_string()
            };

            let is_control = string.chars().next().is_some_and(|c| c.is_control());
            let composing = unsafe { self.hasMarkedText() } || self.ivars().pending_ime_clear.get();

            // A clear earlier in this same actual interpretation can precede
            // the commit. Do not lose its replacement merely because markedText
            // is now empty.
            if composing && self.is_ime_enabled() && !is_control {
                self.ivars().pending_ime_clear.set(false);
                self.ivars().ime_state.set(ImeState::Committed);
                // An explicit replacement names the currently adopted
                // visible frame. Do not change that frame with a synthetic
                // empty preedit before delivering the qualified commit.
                if replacement.is_none() {
                    self.queue_ime_event(Ime::Preedit(String::new(), None), None);
                }
                self.queue_ime_event_with_replacement(Ime::Commit(string), None, replacement);
                if !self.ivars().interpreting_ime.get() {
                    *self.ivars().marked_text.borrow_mut() = NSMutableAttributedString::new();
                    self.ivars().ime_state.set(ImeState::Ground);
                }
            } else if !composing
                && self.ivars().ime_context.get().is_some()
                && self.ivars().ime_allowed.get()
                && (replacement.is_some() || !string.is_empty())
                && !string.chars().any(char::is_control)
                && (replacement.is_some() || self.accepts_direct_ime_text(&string))
            {
                // An unmarked insertText is either the normal printable key
                // (which Winit already forwards) or real substituted text.
                // Outside keyDown the actual callback itself is the source.
                if !self.is_ime_enabled() {
                    *self.ivars().input_source.borrow_mut() = self.current_input_source();
                    self.queue_ime_event(Ime::Enabled, None);
                }
                let interpreting = self.ivars().interpreting_ime.get();
                self.ivars().ime_state.set(if interpreting {
                    ImeState::Committed
                } else {
                    ImeState::Ground
                });
                self.queue_ime_event_with_replacement(Ime::Commit(string), None, replacement);
            }
        }

        // Basically, we're sent this message whenever a keyboard event that doesn't generate a "human
        // readable" character happens, i.e. newlines, tabs, and Ctrl+C.
        #[method(doCommandBySelector:)]
        fn do_command_by_selector(&self, _command: Sel) {
            trace_scope!("doCommandBySelector:");
            // We shouldn't forward any character from just committed text, since we'll end up sending
            // it twice with some IMEs like Korean one. We'll also always send `Enter` in that case,
            // which is not desired given it was used to confirm IME input.
            if self.ivars().ime_state.get() == ImeState::Committed {
                return;
            }

            self.ivars().forward_key_to_app.set(true);

            if unsafe { self.hasMarkedText() } && self.ivars().ime_state.get() == ImeState::Preedit
            {
                // Leave preedit so that we also report the key-up for this key.
                self.ivars().ime_state.set(ImeState::Ground);
            }
        }
    }

    unsafe impl WinitView {
        #[method(keyDown:)]
        fn key_down(&self, event: &NSEvent) {
            trace_scope!("keyDown:");
            let origin = self.capture_native_input(event, None);
            {
                let mut prev_input_source = self.ivars().input_source.borrow_mut();
                let current_input_source = self.current_input_source();
                if *prev_input_source != current_input_source && self.is_ime_enabled() {
                    *prev_input_source = current_input_source;
                    drop(prev_input_source);
                    self.ivars().ime_state.set(ImeState::Disabled);
                    self.ivars().pending_ime_clear.set(false);
                    *self.ivars().marked_text.borrow_mut() = NSMutableAttributedString::new();
                    self.discard_platform_ime();
                    self.queue_ime_event(Ime::Disabled, Some(crate::platform::macos::MacOSImeEnd::SourceChanged));
                }
            }

            // Get the characters from the event.
            let old_ime_state = self.ivars().ime_state.get();
            self.ivars().forward_key_to_app.set(false);
            let event = replace_event(event, self.option_as_alt());

            // The `interpretKeyEvents` function might call
            // `setMarkedText`, `insertText`, and `doCommandBySelector`.
            // It's important that we call this before queuing the KeyboardInput, because
            // we must send the `KeyboardInput` event during IME if it triggered
            // `doCommandBySelector`. (doCommandBySelector means that the keyboard input
            // is not handled by IME and should be handled by the application)
            let mut composition_ended = false;
            let mut refused_replacement = false;
            if self.ivars().ime_allowed.get() {
                let events_for_nsview = NSArray::from_slice(&[&*event]);
                let was_interpreting = self.ivars().interpreting_ime.replace(true);
                let previous_key = self.ivars().interpreting_key.replace(Some(InterpretingKey {
                    event: event.clone(),
                    refused_replacement: false,
                }));
                unsafe { self.interpretKeyEvents(&events_for_nsview) };
                refused_replacement = self.ivars().interpreting_key.replace(previous_key)
                    .expect("original dynamic interpretation").refused_replacement;
                self.ivars().interpreting_ime.set(was_interpreting);
                if !was_interpreting {
                    composition_ended = self.finish_ime_clear();
                }

                // If the text was committed we must treat the next keyboard event as IME related.
                if self.ivars().ime_state.get() == ImeState::Committed {
                    // Remove any marked text, so normal input can continue.
                    *self.ivars().marked_text.borrow_mut() = NSMutableAttributedString::new();
                }
            }

            self.update_modifiers(&event, false, &origin);

            let had_ime_input = match self.ivars().ime_state.get() {
                ImeState::Committed => {
                    // Allow normal input after the commit.
                    self.ivars().ime_state.set(ImeState::Ground);
                    true
                }
                ImeState::Preedit => true,
                // `key_down` could result in preedit clear, so compare old and current state.
                _ => old_ime_state != self.ivars().ime_state.get(),
            };

            let forward = self.ivars().forward_key_to_app.get();
            if !refused_replacement && ((!had_ime_input && !composition_ended) || forward) {
                let key_event = create_key_event(&event, true, unsafe { event.isARepeat() });
                // A key that actually ended IME composition is not also a
                // user cancellation of the surrounding editor.
                if composition_ended && key_event.physical_key == crate::keyboard::PhysicalKey::Code(crate::keyboard::KeyCode::Escape) {
                    return;
                }
                self.queue_native_event(&origin, WindowEvent::KeyboardInput {
                    device_id: DEVICE_ID,
                    event: key_event,
                    is_synthetic: false,
                });
            }
        }

        #[method(keyUp:)]
        fn key_up(&self, event: &NSEvent) {
            trace_scope!("keyUp:");
            let origin = self.capture_native_input(event, None);

            let event = replace_event(event, self.option_as_alt());
            self.update_modifiers(&event, false, &origin);

            // We want to send keyboard input when we are currently in the ground state.
            if matches!(
                self.ivars().ime_state.get(),
                ImeState::Ground | ImeState::Disabled
            ) {
                self.queue_native_event(&origin, WindowEvent::KeyboardInput {
                    device_id: DEVICE_ID,
                    event: create_key_event(&event, false, false),
                    is_synthetic: false,
                });
            }
        }

        #[method(flagsChanged:)]
        fn flags_changed(&self, event: &NSEvent) {
            trace_scope!("flagsChanged:");

            let origin = self.capture_native_input(event, None);
            self.update_modifiers(event, true, &origin);
        }

        #[method(insertTab:)]
        fn insert_tab(&self, _sender: Option<&AnyObject>) {
            trace_scope!("insertTab:");
            let window = self.window();
            if let Some(first_responder) = window.firstResponder() {
                if *first_responder == ***self {
                    window.selectNextKeyView(Some(self))
                }
            }
        }

        #[method(insertBackTab:)]
        fn insert_back_tab(&self, _sender: Option<&AnyObject>) {
            trace_scope!("insertBackTab:");
            let window = self.window();
            if let Some(first_responder) = window.firstResponder() {
                if *first_responder == ***self {
                    window.selectPreviousKeyView(Some(self))
                }
            }
        }

        // Allows us to receive Cmd-. (the shortcut for closing a dialog)
        // https://bugs.eclipse.org/bugs/show_bug.cgi?id=300620#c6
        #[method(cancelOperation:)]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            let mtm = MainThreadMarker::from(self);
            trace_scope!("cancelOperation:");

            let event = NSApplication::sharedApplication(mtm)
                .currentEvent()
                .expect("could not find current event");
            let origin = self.capture_native_input(&event, None);

            self.update_modifiers(&event, false, &origin);
            let event = create_key_event(&event, true, unsafe { event.isARepeat() });

            self.queue_native_event(&origin, WindowEvent::KeyboardInput {
                device_id: DEVICE_ID,
                event,
                is_synthetic: false,
            });
        }

        // In the past (?), `mouseMoved:` events were not generated when the
        // user hovered over a window from a separate window, and as such the
        // application might not know the location of the mouse in the event.
        //
        // To fix this, we emit `mouse_motion` inside of mouse click, mouse
        // scroll, magnify and other gesture event handlers, to ensure that
        // the application's state of where the mouse click was located is up
        // to date.
        //
        // See https://github.com/rust-windowing/winit/pull/1490 for history.

        #[method(mouseDown:)]
        fn mouse_down(&self, event: &NSEvent) {
            trace_scope!("mouseDown:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Pressed, &origin);
        }

        #[method(mouseUp:)]
        fn mouse_up(&self, event: &NSEvent) {
            trace_scope!("mouseUp:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Released, &origin);
        }

        #[method(rightMouseDown:)]
        fn right_mouse_down(&self, event: &NSEvent) {
            trace_scope!("rightMouseDown:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Pressed, &origin);
        }

        #[method(rightMouseUp:)]
        fn right_mouse_up(&self, event: &NSEvent) {
            trace_scope!("rightMouseUp:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Released, &origin);
        }

        #[method(otherMouseDown:)]
        fn other_mouse_down(&self, event: &NSEvent) {
            trace_scope!("otherMouseDown:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Pressed, &origin);
        }

        #[method(otherMouseUp:)]
        fn other_mouse_up(&self, event: &NSEvent) {
            trace_scope!("otherMouseUp:");
            let origin = self.capture_native_input(event, Some(unsafe { event.clickCount() }));
            self.mouse_motion(event, &origin);
            self.mouse_click(event, ElementState::Released, &origin);
        }

        // No tracing on these because that would be overly verbose

        #[method(mouseMoved:)]
        fn mouse_moved(&self, event: &NSEvent) {
            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);
        }

        #[method(mouseDragged:)]
        fn mouse_dragged(&self, event: &NSEvent) {
            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);
        }

        #[method(rightMouseDragged:)]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);
        }

        #[method(otherMouseDragged:)]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);
        }

        #[method(mouseEntered:)]
        fn mouse_entered(&self, event: &NSEvent) {
            trace_scope!("mouseEntered:");
            let origin = self.capture_native_input(event, None);
            self.queue_native_event(&origin, WindowEvent::CursorEntered {
                device_id: DEVICE_ID,
            });
        }

        #[method(mouseExited:)]
        fn mouse_exited(&self, event: &NSEvent) {
            trace_scope!("mouseExited:");

            let origin = self.capture_native_input(event, None);
            self.queue_native_event(&origin, WindowEvent::CursorLeft {
                device_id: DEVICE_ID,
            });
        }

        #[method(scrollWheel:)]
        fn scroll_wheel(&self, event: &NSEvent) {
            trace_scope!("scrollWheel:");

            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);

            let delta = {
                let (x, y) = unsafe { (event.scrollingDeltaX(), event.scrollingDeltaY()) };
                if unsafe { event.hasPreciseScrollingDeltas() } {
                    let delta = LogicalPosition::new(x, y).to_physical(self.scale_factor());
                    MouseScrollDelta::PixelDelta(delta)
                } else {
                    MouseScrollDelta::LineDelta(x as f32, y as f32)
                }
            };

            // The "momentum phase," if any, has higher priority than touch phase (the two should
            // be mutually exclusive anyhow, which is why the API is rather incoherent). If no momentum
            // phase is recorded (or rather, the started/ended cases of the momentum phase) then we
            // report the touch phase.
            #[allow(non_upper_case_globals)]
            let phase = match unsafe { event.momentumPhase() } {
                NSEventPhase::MayBegin | NSEventPhase::Began => TouchPhase::Started,
                NSEventPhase::Ended | NSEventPhase::Cancelled => TouchPhase::Ended,
                _ => match unsafe { event.phase() } {
                    NSEventPhase::MayBegin | NSEventPhase::Began => TouchPhase::Started,
                    NSEventPhase::Ended | NSEventPhase::Cancelled => TouchPhase::Ended,
                    _ => TouchPhase::Moved,
                },
            };

            self.update_modifiers(event, false, &origin);

            self.ivars().app_delegate.maybe_queue_device_event(DeviceEvent::MouseWheel { delta });
            self.queue_native_event(&origin, WindowEvent::MouseWheel {
                device_id: DEVICE_ID,
                delta,
                phase,
            });
        }

        #[method(magnifyWithEvent:)]
        fn magnify_with_event(&self, event: &NSEvent) {
            trace_scope!("magnifyWithEvent:");

            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);

            #[allow(non_upper_case_globals)]
            let phase = match unsafe { event.phase() } {
                NSEventPhase::Began => TouchPhase::Started,
                NSEventPhase::Changed => TouchPhase::Moved,
                NSEventPhase::Cancelled => TouchPhase::Cancelled,
                NSEventPhase::Ended => TouchPhase::Ended,
                _ => return,
            };

            self.queue_native_event(&origin, WindowEvent::PinchGesture {
                device_id: DEVICE_ID,
                delta: unsafe { event.magnification() },
                phase,
            });
        }

        #[method(smartMagnifyWithEvent:)]
        fn smart_magnify_with_event(&self, event: &NSEvent) {
            trace_scope!("smartMagnifyWithEvent:");

            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);

            self.queue_native_event(&origin, WindowEvent::DoubleTapGesture {
                device_id: DEVICE_ID,
            });
        }

        #[method(rotateWithEvent:)]
        fn rotate_with_event(&self, event: &NSEvent) {
            trace_scope!("rotateWithEvent:");

            let origin = self.capture_native_input(event, None);
            self.mouse_motion(event, &origin);

            #[allow(non_upper_case_globals)]
            let phase = match unsafe { event.phase() } {
                NSEventPhase::Began => TouchPhase::Started,
                NSEventPhase::Changed => TouchPhase::Moved,
                NSEventPhase::Cancelled => TouchPhase::Cancelled,
                NSEventPhase::Ended => TouchPhase::Ended,
                _ => return,
            };

            self.queue_native_event(&origin, WindowEvent::RotationGesture {
                device_id: DEVICE_ID,
                delta: unsafe { event.rotation() },
                phase,
            });
        }

        #[method(pressureChangeWithEvent:)]
        fn pressure_change_with_event(&self, event: &NSEvent) {
            trace_scope!("pressureChangeWithEvent:");

            let origin = self.capture_native_input(event, None);
            self.queue_native_event(&origin, WindowEvent::TouchpadPressure {
                device_id: DEVICE_ID,
                pressure: unsafe { event.pressure() },
                stage: unsafe { event.stage() } as i64,
            });
        }

        // Allows us to receive Ctrl-Tab and Ctrl-Esc.
        // Note that this *doesn't* help with any missing Cmd inputs.
        // https://github.com/chromium/chromium/blob/a86a8a6bcfa438fa3ac2eba6f02b3ad1f8e0756f/ui/views/cocoa/bridged_content_view.mm#L816
        #[method(_wantsKeyDownForEvent:)]
        fn wants_key_down_for_event(&self, _event: &NSEvent) -> bool {
            trace_scope!("_wantsKeyDownForEvent:");
            true
        }

        #[method(acceptsFirstMouse:)]
        fn accepts_first_mouse(&self, _event: &NSEvent) -> bool {
            trace_scope!("acceptsFirstMouse:");
            self.ivars().accepts_first_mouse
        }
    }
);

impl WinitView {
    pub(super) fn new(
        app_delegate: &ApplicationDelegate,
        window: &WinitWindow,
        accepts_first_mouse: bool,
        option_as_alt: OptionAsAlt,
    ) -> Retained<Self> {
        let mtm = MainThreadMarker::from(window);
        let this = mtm.alloc().set_ivars(ViewState {
            app_delegate: app_delegate.retain(),
            native_window_lifetime: app_delegate.allocate_native_ordinal(),
            cursor_state: Default::default(),
            ime_position: Default::default(),
            ime_size: Default::default(),
            modifiers: Default::default(),
            phys_modifiers: Default::default(),
            tracking_rect: Default::default(),
            ime_state: Default::default(),
            input_source: Default::default(),
            ime_allowed: Default::default(),
            ime_context: Default::default(),
            ime_query: Default::default(),
            pending_ime_mark: Default::default(),
            interpreting_ime: Default::default(),
            interpreting_key: Default::default(),
            pending_ime_clear: Default::default(),
            discarding_ime: Default::default(),
            forward_key_to_app: Default::default(),
            marked_text: Default::default(),
            accepts_first_mouse,
            _ns_window: WeakId::new(&window.retain()),
            option_as_alt: Cell::new(option_as_alt),
        });
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };

        this.setPostsFrameChangedNotifications(true);
        let notification_center = unsafe { NSNotificationCenter::defaultCenter() };
        unsafe {
            notification_center.addObserver_selector_name_object(
                &this,
                sel!(frameDidChange:),
                Some(NSViewFrameDidChangeNotification),
                Some(&this),
            )
        }

        *this.ivars().input_source.borrow_mut() = this.current_input_source();

        this
    }

    fn window(&self) -> Retained<WinitWindow> {
        // TODO: Simply use `window` property on `NSView`.
        // That only returns a window _after_ the view has been attached though!
        // (which is incompatible with `frameDidChange:`)
        //
        // unsafe { msg_send_id![self, window] }
        self.ivars()._ns_window.load().expect("view to have a window")
    }

    fn capture_native_input(
        &self,
        event: &NSEvent,
        click_count: Option<isize>,
    ) -> Rc<MacOSNativeInput> {
        let app = &self.ivars().app_delegate;
        Rc::new(MacOSNativeInput {
            window: crate::window::WindowId(self.window().id()),
            window_lifetime: self.ivars().native_window_lifetime,
            event_id: app.allocate_native_ordinal(),
            event: event.retain(),
            click_count,
        })
    }

    fn queue_native_event(&self, input: &Rc<MacOSNativeInput>, event: WindowEvent) {
        let app = &self.ivars().app_delegate;
        app.maybe_queue_native_window_event(
            input.window.0,
            event,
            MacOSNativeInputOrigin {
                input: Rc::clone(input),
                sequence: app.allocate_native_ordinal(),
            },
        );
    }

    fn queue_event(&self, event: WindowEvent) {
        self.ivars().app_delegate.maybe_queue_window_event(self.window().id(), event);
    }

    fn queue_ime_event(&self, event: Ime, end: Option<crate::platform::macos::MacOSImeEnd>) {
        self.queue_ime_event_with_replacement(event, end, None);
    }

    fn queue_ime_event_with_replacement(
        &self,
        event: Ime,
        end: Option<crate::platform::macos::MacOSImeEnd>,
        replacement: Option<MacOSImeReplacement>,
    ) {
        // Commit/end can change committed text or restore replaced text.
        // Only the application owns that next document and geometry.
        if end.is_some() || matches!(&event, Ime::Commit(_)) {
            self.clear_ime_query();
        }
        if let Some(context) = self.ivars().ime_context.get() {
            self.ivars().app_delegate.maybe_queue_ime_window_event(
                self.window().id(),
                event,
                crate::platform::macos::MacOSImeEventFacts { context, end, replacement },
            );
        } else {
            self.queue_event(WindowEvent::Ime(event));
        }
    }

    fn accepts_direct_ime_text(&self, inserted: &str) -> bool {
        let key = self.ivars().interpreting_key.borrow();
        let Some(key) = key.as_ref() else {
            return true;
        };
        let event = &*key.event;
        if self.ivars().forward_key_to_app.get() {
            return false;
        }
        let mods = event_mods(event).state;
        if mods.control_key() || mods.super_key() || option_is_alt(event, self.option_as_alt()) {
            return false;
        }
        if unsafe { event.characters() }.is_some_and(|text| text.to_string() == inserted) {
            return false;
        }
        if mods.alt_key()
            && unsafe { event.charactersIgnoringModifiers() }
                .is_some_and(|text| text.to_string() == inserted)
        {
            return false;
        }
        true
    }

    fn finish_ime_clear(&self) -> bool {
        if !self.ivars().pending_ime_clear.replace(false) {
            return false;
        }
        self.queue_ime_event(
            Ime::Preedit(String::new(), None),
            Some(crate::platform::macos::MacOSImeEnd::CompositionEnded),
        );
        true
    }

    fn discard_platform_ime(&self) {
        self.ivars().discarding_ime.set(true);
        self.inputContext().expect("input context").discardMarkedText();
        self.ivars().discarding_ime.set(false);
    }

    fn clear_ime_query(&self) {
        self.ivars().ime_query.borrow_mut().take();
        self.ivars().pending_ime_mark.set(None);
    }

    /// Resolve the callback's explicit range against the actual frame it
    /// read. An exact pending marked range needs no new version: it means
    /// the same original composition baseline. No other pending range is
    /// interpreted against an older adopted document.
    fn qualified_ime_replacement(&self, native: NSRange) -> Option<Option<MacOSImeReplacement>> {
        if native.location == NSNotFound as usize || self.ivars().ime_context.get().is_none() {
            return Some(None);
        }
        let result = (|| {
            let range = rust_range(native)?;
            if let Some(pending) = self.ivars().pending_ime_mark.get() {
                return (range
                    == (pending.replaced.location..pending.replaced.location + pending.length))
                    .then_some(None);
            }
            let query = self.ivars().ime_query.borrow();
            let query = query.as_ref()?;
            let bytes = query_bytes(&query.text, range.clone())?;
            if let Some(marked) = query.marked.as_ref() {
                if &range == marked {
                    return Some(None);
                }
                // Partial overlap has no established committed-range meaning.
                if range.start < marked.end && range.end > marked.start {
                    return None;
                }
            }
            Some(Some(MacOSImeReplacement {
                visible_range: [bytes.start, bytes.end],
                version: query.version,
            }))
        })();
        if result.is_none() {
            if let Some(key) = self.ivars().interpreting_key.borrow_mut().as_mut() {
                key.refused_replacement = true;
            }
        }
        result
    }

    fn observe_native_mark(&self, length: usize, selected: NSRange, replacement: NSRange) {
        if length == 0 {
            // An empty native mark may precede insertText within the same
            // interpretation. Retain its exact source until that call ends.
            // The pending-clear queries themselves refuse stale geometry.
            return;
        }
        let replaced = {
            let query = self.ivars().ime_query.borrow();
            let Some(query) = query.as_ref() else { return };
            if replacement.location != NSNotFound as usize {
                // Retargeting outside a mark restores its committed fragment;
                // only the next application frame knows that visible text.
                query.marked.is_none().then_some(replacement)
            } else {
                Some(self.ivars().pending_ime_mark.get().map(|mark| mark.replaced).unwrap_or_else(
                    || ns_range(query.marked.clone().unwrap_or_else(|| query.selected_range())),
                ))
            }
        };
        let Some(replaced) = replaced else {
            self.clear_ime_query();
            return;
        };
        let selected = if selected.location == NSNotFound as usize {
            not_found()
        } else {
            let start = selected.location.min(length);
            let end = selected.location.saturating_add(selected.length).min(length);
            NSRange::new(replaced.location + start, end - start)
        };
        self.ivars().pending_ime_mark.set(Some(PendingImeMark { replaced, selected, length }));
    }

    pub(super) fn set_ime_query(&self, query: MacOSImeQuery) -> bool {
        if self.ivars().ime_context.get() != Some(query.context) || !query.valid() {
            return false;
        }
        if let Some(pending) = self.ivars().pending_ime_mark.get() {
            let actual = self.ivars().marked_text.borrow().length();
            if query.marked.as_ref() != Some(&(pending.replaced.location..pending.replaced.location + actual))
                || (pending.selected.location != NSNotFound as usize
                    && ns_range(query.selected_range()) != pending.selected)
            {
                return false;
            }
        } else if self.ivars().ime_query.borrow().as_ref() == Some(&query) {
            return true;
        }
        let native_mark = self.ivars().marked_text.borrow().string().to_string();
        let projected_mark = query.marked.clone().and_then(|range| query.substring(range)).unwrap_or("");
        if native_mark != projected_mark {
            return false;
        }
        self.ivars().pending_ime_mark.set(None);
        *self.ivars().ime_query.borrow_mut() = Some(query);
        self.inputContext().expect("input context").invalidateCharacterCoordinates();
        true
    }

    pub(super) fn set_ime_context(&self, context: Option<crate::platform::macos::MacOSImeContext>) {
        if self.ivars().ime_context.get() == context {
            return;
        }
        // Keep the old association through the actual cancellation callback
        // and any resulting terminal output.
        self.set_ime_allowed(false);
        self.clear_ime_query();
        self.ivars().ime_context.set(context);
        if context.is_some() {
            self.set_ime_allowed(true);
        }
    }

    fn scale_factor(&self) -> f64 {
        self.window().backingScaleFactor() as f64
    }

    fn is_ime_enabled(&self) -> bool {
        !matches!(self.ivars().ime_state.get(), ImeState::Disabled)
    }

    fn current_input_source(&self) -> String {
        self.inputContext()
            .expect("input context")
            .selectedKeyboardInputSource()
            .map(|input_source| input_source.to_string())
            .unwrap_or_default()
    }

    pub(super) fn cursor_icon(&self) -> Retained<NSCursor> {
        self.ivars().cursor_state.borrow().cursor.clone()
    }

    pub(super) fn set_cursor_icon(&self, icon: Retained<NSCursor>) {
        let mut cursor_state = self.ivars().cursor_state.borrow_mut();
        cursor_state.cursor = icon;
    }

    /// Set whether the cursor should be visible or not.
    ///
    /// Returns whether the state changed.
    pub(super) fn set_cursor_visible(&self, visible: bool) -> bool {
        let mut cursor_state = self.ivars().cursor_state.borrow_mut();
        if visible != cursor_state.visible {
            cursor_state.visible = visible;
            true
        } else {
            false
        }
    }

    pub(super) fn set_ime_allowed(&self, ime_allowed: bool) {
        if self.ivars().ime_allowed.get() == ime_allowed {
            return;
        }
        self.ivars().ime_allowed.set(ime_allowed);
        if self.ivars().ime_allowed.get() {
            return;
        }

        // Cancel the original platform composition before changing the
        // association. discardMarkedText can synchronously call unmarkText.
        let was_enabled = self.ivars().ime_state.get() != ImeState::Disabled;
        self.ivars().ime_state.set(ImeState::Disabled);
        self.ivars().pending_ime_clear.set(false);
        *self.ivars().marked_text.borrow_mut() = NSMutableAttributedString::new();
        self.discard_platform_ime();
        if was_enabled || self.ivars().ime_context.get().is_some() {
            self.queue_ime_event(
                Ime::Disabled,
                Some(crate::platform::macos::MacOSImeEnd::BindingRevoked),
            );
        }
    }

    pub(super) fn set_ime_cursor_area(&self, position: NSPoint, size: NSSize) {
        self.ivars().ime_position.set(position);
        self.ivars().ime_size.set(size);
        let input_context = self.inputContext().expect("input context");
        input_context.invalidateCharacterCoordinates();
    }

    /// Reset modifiers and emit a synthetic ModifiersChanged event if deemed necessary.
    pub(super) fn reset_modifiers(&self) {
        if !self.ivars().modifiers.get().state().is_empty() {
            self.ivars().modifiers.set(Modifiers::default());
            self.queue_event(WindowEvent::ModifiersChanged(self.ivars().modifiers.get()));
        }
    }

    pub(super) fn set_option_as_alt(&self, value: OptionAsAlt) {
        self.ivars().option_as_alt.set(value)
    }

    pub(super) fn option_as_alt(&self) -> OptionAsAlt {
        self.ivars().option_as_alt.get()
    }

    /// Update modifiers if `event` has something different
    fn update_modifiers(
        &self,
        ns_event: &NSEvent,
        is_flags_changed_event: bool,
        origin: &Rc<MacOSNativeInput>,
    ) {
        use ElementState::{Pressed, Released};

        let current_modifiers = event_mods(ns_event);
        let prev_modifiers = self.ivars().modifiers.get();
        self.ivars().modifiers.set(current_modifiers);

        // This function was called form the flagsChanged event, which is triggered
        // when the user presses/releases a modifier even if the same kind of modifier
        // has already been pressed.
        //
        // When flags changed event has key code of zero it means that event doesn't carry any key
        // event, thus we can't generate regular presses based on that. The `ModifiersChanged`
        // later will work though, since the flags are attached to the event and contain valid
        // information.
        'send_event: {
            if is_flags_changed_event && unsafe { ns_event.keyCode() } != 0 {
                let scancode = unsafe { ns_event.keyCode() };
                let physical_key = scancode_to_physicalkey(scancode as u32);

                let logical_key = code_to_key(physical_key, scancode);
                // Ignore processing of unknown modifiers because we can't determine whether
                // it was pressed or release reliably.
                //
                // Furthermore, sometimes normal keys are reported inside flagsChanged:, such as
                // when holding Caps Lock while pressing another key, see:
                // https://github.com/alacritty/alacritty/issues/8268
                let Some(event_modifier) = key_to_modifier(&logical_key) else {
                    break 'send_event;
                };

                let mut event = KeyEvent {
                    location: code_to_location(physical_key),
                    logical_key: logical_key.clone(),
                    physical_key,
                    repeat: false,
                    // We'll correct this later.
                    state: Pressed,
                    text: None,
                    platform_specific: KeyEventExtra {
                        text_with_all_modifiers: None,
                        key_without_modifiers: logical_key.clone(),
                    },
                };

                let location_mask = ModLocationMask::from_location(event.location);

                let mut phys_mod_state = self.ivars().phys_modifiers.borrow_mut();
                let phys_mod =
                    phys_mod_state.entry(logical_key).or_insert(ModLocationMask::empty());

                let is_active = current_modifiers.state().contains(event_modifier);
                let mut events = VecDeque::with_capacity(2);

                // There is no API for getting whether the button was pressed or released
                // during this event. For this reason we have to do a bit of magic below
                // to come up with a good guess whether this key was pressed or released.
                // (This is not trivial because there are multiple buttons that may affect
                // the same modifier)
                if !is_active {
                    event.state = Released;
                    if phys_mod.contains(ModLocationMask::LEFT) {
                        let mut event = event.clone();
                        event.location = KeyLocation::Left;
                        event.physical_key = get_left_modifier_code(&event.logical_key).into();
                        events.push_back(WindowEvent::KeyboardInput {
                            device_id: DEVICE_ID,
                            event,
                            is_synthetic: false,
                        });
                    }
                    if phys_mod.contains(ModLocationMask::RIGHT) {
                        event.location = KeyLocation::Right;
                        event.physical_key = get_right_modifier_code(&event.logical_key).into();
                        events.push_back(WindowEvent::KeyboardInput {
                            device_id: DEVICE_ID,
                            event,
                            is_synthetic: false,
                        });
                    }
                    *phys_mod = ModLocationMask::empty();
                } else {
                    if *phys_mod == location_mask {
                        // Here we hit a contradiction:
                        // The modifier state was "changed" to active,
                        // yet the only pressed modifier key was the one that we
                        // just got a change event for.
                        // This seemingly means that the only pressed modifier is now released,
                        // but at the same time the modifier became active.
                        //
                        // But this scenario is possible if we released modifiers
                        // while the application was not in focus. (Because we don't
                        // get informed of modifier key events while the application
                        // is not focused)

                        // In this case we prioritize the information
                        // about the current modifier state which means
                        // that the button was pressed.
                        event.state = Pressed;
                    } else {
                        phys_mod.toggle(location_mask);
                        let is_pressed = phys_mod.contains(location_mask);
                        event.state = if is_pressed { Pressed } else { Released };
                    }

                    events.push_back(WindowEvent::KeyboardInput {
                        device_id: DEVICE_ID,
                        event,
                        is_synthetic: false,
                    });
                }

                drop(phys_mod_state);

                for event in events {
                    self.queue_native_event(origin, event);
                }
            }
        }

        if prev_modifiers == current_modifiers {
            return;
        }

        self.queue_native_event(
            origin,
            WindowEvent::ModifiersChanged(self.ivars().modifiers.get()),
        );
    }

    fn mouse_click(
        &self,
        event: &NSEvent,
        button_state: ElementState,
        origin: &Rc<MacOSNativeInput>,
    ) {
        let button = mouse_button(event);

        self.update_modifiers(event, false, origin);

        self.queue_native_event(
            origin,
            WindowEvent::MouseInput { device_id: DEVICE_ID, state: button_state, button },
        );
    }

    fn mouse_motion(&self, event: &NSEvent, origin: &Rc<MacOSNativeInput>) {
        let window_point = unsafe { event.locationInWindow() };
        let view_point = self.convertPoint_fromView(window_point, None);
        let frame = self.frame();

        if view_point.x.is_sign_negative()
            || view_point.y.is_sign_negative()
            || view_point.x > frame.size.width
            || view_point.y > frame.size.height
        {
            let mouse_buttons_down = unsafe { NSEvent::pressedMouseButtons() };
            if mouse_buttons_down == 0 {
                // Point is outside of the client area (view) and no buttons are pressed
                return;
            }
        }

        let view_point = LogicalPosition::new(view_point.x, view_point.y);

        self.update_modifiers(event, false, origin);

        self.queue_native_event(
            origin,
            WindowEvent::CursorMoved {
                device_id: DEVICE_ID,
                position: view_point.to_physical(self.scale_factor()),
            },
        );
    }
}

/// Get the mouse button from the NSEvent.
fn mouse_button(event: &NSEvent) -> MouseButton {
    // The buttonNumber property only makes sense for the mouse events:
    // NSLeftMouse.../NSRightMouse.../NSOtherMouse...
    // For the other events, it's always set to 0.
    // MacOS only defines the left, right and middle buttons, 3..=31 are left as generic buttons,
    // but 3 and 4 are very commonly used as Back and Forward by hardware vendors and applications.
    match unsafe { event.buttonNumber() } {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        n => MouseButton::Other(n as u16),
    }
}

fn not_found() -> NSRange {
    NSRange::new(NSNotFound as NSUInteger, 0)
}

fn ns_range(range: std::ops::Range<usize>) -> NSRange {
    NSRange::new(range.start, range.end - range.start)
}

fn rust_range(range: NSRange) -> Option<std::ops::Range<usize>> {
    if range.location == NSNotFound as usize {
        return None;
    }
    Some(range.location..range.location.checked_add(range.length)?)
}

unsafe fn write_range(target: *mut NSRange, range: NSRange) {
    if !target.is_null() {
        // SAFETY: The caller supplies the actual writable out pointer.
        unsafe { target.write(range) };
    }
}

fn option_is_alt(event: &NSEvent, option_as_alt: OptionAsAlt) -> bool {
    let ev_mods = event_mods(event).state;
    (match option_as_alt {
        OptionAsAlt::OnlyLeft if lalt_pressed(event) => true,
        OptionAsAlt::OnlyRight if ralt_pressed(event) => true,
        OptionAsAlt::Both if ev_mods.alt_key() => true,
        _ => false,
    }) && !ev_mods.control_key() && !ev_mods.super_key()
}

// NOTE: to get option as alt working we need to rewrite events
// we're getting from the operating system, which makes it
// impossible to provide such events as extra in `KeyEvent`.
fn replace_event(event: &NSEvent, option_as_alt: OptionAsAlt) -> Retained<NSEvent> {
    if option_is_alt(event, option_as_alt) {
        let ns_chars = unsafe {
            event.charactersIgnoringModifiers().expect("expected characters to be non-null")
        };

        unsafe {
            NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                event.r#type(),
                event.locationInWindow(),
                event.modifierFlags(),
                event.timestamp(),
                event.windowNumber(),
                None,
                &ns_chars,
                &ns_chars,
                event.isARepeat(),
                event.keyCode(),
            )
            .unwrap()
        }
    } else {
        event.copy()
    }
}
