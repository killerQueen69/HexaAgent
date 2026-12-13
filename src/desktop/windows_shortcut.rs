use global_hotkey::{
    Error,
    hotkey::{Code, HotKey, Modifiers},
};
use std::ffi::c_void;
use windows::{
    Win32::{
        Foundation::ERROR_HOTKEY_ALREADY_REGISTERED,
        UI::{
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::{MSG, WM_HOTKEY},
        },
    },
    core::HRESULT,
};

pub struct Manager;

impl Manager {
    pub fn register(&self, key: HotKey) -> global_hotkey::Result<()> {
        let (vk, modifiers) = registration(key).ok_or_else(|| {
            Error::FailedToRegister(format!("Unsupported Windows key: {}", key.key))
        })?;
        // SAFETY: Registers a thread-local hotkey with a 12-bit ID and no-repeat flag.
        unsafe { RegisterHotKey(None, id(vk, modifiers) as i32, modifiers | MOD_NOREPEAT, vk) }
            .map_err(|error| {
                if error.code() == HRESULT::from_win32(ERROR_HOTKEY_ALREADY_REGISTERED.0) {
                    Error::AlreadyRegistered(key)
                } else {
                    Error::FailedToRegister(error.to_string())
                }
            })
    }

    pub fn unregister(&self, key: HotKey) -> global_hotkey::Result<()> {
        let id = event_id(key).ok_or(Error::FailedToUnRegister(key))?;
        // SAFETY: Unregisters the thread-local hotkey ID associated with `key`.
        unsafe { UnregisterHotKey(None, id as i32) }.map_err(|_| Error::FailedToUnRegister(key))
    }
}

pub fn event_id(key: HotKey) -> Option<u32> {
    registration(key).map(|(vk, modifiers)| id(vk, modifiers))
}

fn id(vk: u32, modifiers: HOT_KEY_MODIFIERS) -> u32 {
    // Application hotkey IDs must be at most 0xBFFF. The four modifier bits and VK fit in 12 bits.
    (modifiers.0 << 8) | vk
}

/// The pointer must refer to the current message supplied by Tao's Windows event loop.
pub unsafe fn message_id(message: *const c_void) -> Option<u32> {
    // SAFETY: Caller guarantees `message` points to a valid `MSG` for the duration of this call.
    let message = unsafe { &*message.cast::<MSG>() };
    (message.message == WM_HOTKEY && message.hwnd.0.is_null()).then_some(message.wParam.0 as u32)
}

fn registration(key: HotKey) -> Option<(u32, HOT_KEY_MODIFIERS)> {
    let mut modifiers = HOT_KEY_MODIFIERS(0);
    for (flag, native) in [
        (Modifiers::ALT, MOD_ALT),
        (Modifiers::CONTROL, MOD_CONTROL),
        (Modifiers::SHIFT, MOD_SHIFT),
        (Modifiers::META, MOD_WIN),
    ] {
        if key.mods.contains(flag) {
            modifiers |= native;
        }
    }
    let vk = if key.key == Code::Pause && key.mods.contains(Modifiers::CONTROL) {
        VK_CANCEL
    } else {
        virtual_key(key.key)?
    };
    Some((u32::from(vk.0), modifiers))
}

fn virtual_key(code: Code) -> Option<VIRTUAL_KEY> {
    let name = code.to_string();
    for (prefix, range) in [("Key", b'A'..=b'Z'), ("Digit", b'0'..=b'9')] {
        if let Some([key]) = name.strip_prefix(prefix).map(str::as_bytes)
            && range.contains(key)
        {
            return Some(VIRTUAL_KEY(u16::from(*key)));
        }
    }
    if let Some(key) = name.strip_prefix('F').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&key)
    {
        return Some(VIRTUAL_KEY(VK_F1.0 + key - 1));
    }
    if let Some([key]) = name.strip_prefix("Numpad").map(str::as_bytes)
        && key.is_ascii_digit()
    {
        return Some(VIRTUAL_KEY(VK_NUMPAD0.0 + u16::from(*key - b'0')));
    }
    Some(match code {
        Code::Backquote => VK_OEM_3,
        Code::Backslash => VK_OEM_5,
        Code::Backspace => VK_BACK,
        Code::BracketLeft => VK_OEM_4,
        Code::BracketRight => VK_OEM_6,
        Code::Comma => VK_OEM_COMMA,
        Code::Equal => VK_OEM_PLUS,
        Code::Minus => VK_OEM_MINUS,
        Code::Period => VK_OEM_PERIOD,
        Code::Quote => VK_OEM_7,
        Code::Semicolon => VK_OEM_1,
        Code::Slash => VK_OEM_2,
        Code::ArrowDown => VK_DOWN,
        Code::ArrowLeft => VK_LEFT,
        Code::ArrowRight => VK_RIGHT,
        Code::ArrowUp => VK_UP,
        Code::CapsLock => VK_CAPITAL,
        Code::Delete => VK_DELETE,
        Code::End => VK_END,
        Code::Enter | Code::NumpadEnter => VK_RETURN,
        Code::Escape => VK_ESCAPE,
        Code::Home => VK_HOME,
        Code::Insert => VK_INSERT,
        Code::NumLock => VK_NUMLOCK,
        Code::NumpadAdd => VK_ADD,
        Code::NumpadDecimal => VK_DECIMAL,
        Code::NumpadDivide => VK_DIVIDE,
        Code::NumpadEqual => VK_OEM_NEC_EQUAL,
        Code::NumpadMultiply => VK_MULTIPLY,
        Code::NumpadSubtract => VK_SUBTRACT,
        Code::PageDown => VK_NEXT,
        Code::PageUp => VK_PRIOR,
        Code::Pause => VK_PAUSE,
        Code::PrintScreen => VK_SNAPSHOT,
        Code::ScrollLock => VK_SCROLL,
        Code::Space => VK_SPACE,
        Code::Tab => VK_TAB,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_ids_match_the_registered_chord() {
        let key = "Ctrl+Shift+M".parse().unwrap();
        assert_eq!(
            registration(key),
            Some((u32::from(VK_M.0), MOD_CONTROL | MOD_SHIFT))
        );
        assert_ne!(event_id(key), event_id("Ctrl+Alt+M".parse().unwrap()));
        assert_eq!(
            event_id("Alt+Enter".parse().unwrap()),
            event_id("Alt+NumpadEnter".parse().unwrap())
        );
        assert_eq!(
            registration("Ctrl+Pause".parse().unwrap()).unwrap().0,
            u32::from(VK_CANCEL.0)
        );
    }
}
