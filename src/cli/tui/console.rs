//! Pasted text in the Windows console. It arrives as one key after the other, and reading them one
//! by one takes so long that nobody could tell where the pasted text ends and typing goes on.

use std::{
    fs::File,
    os::windows::io::{AsRawHandle, RawHandle},
};

use windows_sys::Win32::System::Console::{
    GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT, LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED,
    PeekConsoleInputW, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, ReadConsoleInputW, SHIFT_PRESSED,
};

/// How many records to look at in one go.
const RECORDS: usize = 2048;

// Codes of keys.
const TAB: u16 = 0x09;
const ENTER: u16 = 0x0d;
const SHIFT: u16 = 0x10;
const CONTROL: u16 = 0x11;
const ALT: u16 = 0x12;
const DIGITS: std::ops::RangeInclusive<u16> = 0x60..=0x69;

/// What waits in the input of the console.
pub struct Waiting {
    input: Option<File>,
}

impl Waiting {
    pub fn open() -> Self {
        Self { input: File::options().read(true).write(true).open("CONIN$").ok() }
    }

    /// Takes the text at the front, if it has at least `enough` characters. All other input stays.
    pub fn text(&self, enough: usize) -> Option<String> {
        let input = self.input.as_ref()?.as_raw_handle();
        let count = count(input).filter(|count| *count >= enough)?;
        let mut records = vec![INPUT_RECORD::default(); count.min(RECORDS)];
        let mut seen = 0;
        // SAFETY: the handle is open, and the buffer has room for that many records.
        let ok = unsafe {
            PeekConsoleInputW(input, records.as_mut_ptr(), records.len() as u32, &mut seen)
        };
        let (used, text) = text_of(records.get(..seen as usize).filter(|_| ok != 0)?);
        if text.chars().count() < enough {
            return None;
        }
        // SAFETY: the same, and no more records than were seen.
        let ok = unsafe { ReadConsoleInputW(input, records.as_mut_ptr(), used as u32, &mut seen) };
        (ok != 0).then_some(text)
    }
}

fn count(input: RawHandle) -> Option<usize> {
    let mut count = 0;
    // SAFETY: the handle is open.
    let ok = unsafe { GetNumberOfConsoleInputEvents(input, &mut count) };
    (ok != 0).then_some(count as usize)
}

/// The text that the first records stand for, and how many these are. It ends with the first key
/// that is a command.
fn text_of(records: &[INPUT_RECORD]) -> (usize, String) {
    let mut units: Vec<u16> = Vec::new();
    let mut used = 0;
    for (at, record) in records.iter().enumerate() {
        if u32::from(record.EventType) != KEY_EVENT {
            break;
        }
        // SAFETY: the type says that it is a key, and both kinds of characters are plain numbers.
        let (key, unit) =
            unsafe { (record.Event.KeyEvent, record.Event.KeyEvent.uChar.UnicodeChar) };
        let is_down = key.bKeyDown != 0;
        let has = |mask: u32| key.dwControlKeyState & mask != 0;
        let (alt, control) = (
            has(LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED),
            has(LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED),
        );
        let is_part = match key.wVirtualKeyCode {
            // The way to write a character that is not on the keyboard: its number, with Alt held
            // down. It comes with the end of that.
            ALT if !is_down && unit != 0 => {
                units.push(unit);
                true
            }
            SHIFT | CONTROL | ALT => true,
            code if DIGITS.contains(&code) && alt && !control => true,
            _ if !is_down => true,
            ENTER | TAB if alt || control || has(SHIFT_PRESSED) => false,
            ENTER => {
                units.push(u16::from(b'\n'));
                true
            }
            // AltGr is reported as both together.
            code if alt == control && (unit >= 0x20 || code == TAB) && unit != 0x7f => {
                let times = usize::from(key.wRepeatCount.max(1));
                units.extend(std::iter::repeat_n(unit, times));
                true
            }
            _ => false,
        };
        if !is_part {
            break;
        }
        // Some characters have two halves, which stay together.
        if !units.last().is_some_and(|unit| matches!(unit, 0xd800..0xdc00)) {
            used = at + 1;
        }
    }
    if used < records.len() && units.last().is_some_and(|unit| matches!(unit, 0xd800..0xdc00)) {
        units.pop();
    }
    (used, String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Console::{
        FOCUS_EVENT, INPUT_RECORD_0, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
    };

    use super::*;

    fn key(code: u16, unit: u16, is_down: bool, state: u32) -> INPUT_RECORD {
        let key = KEY_EVENT_RECORD {
            bKeyDown: is_down.into(),
            wRepeatCount: 1,
            wVirtualKeyCode: code,
            uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
            dwControlKeyState: state,
            ..Default::default()
        };
        INPUT_RECORD { EventType: KEY_EVENT as u16, Event: INPUT_RECORD_0 { KeyEvent: key } }
    }

    /// Presses and releases a key.
    fn press(code: u16, unit: u16, state: u32) -> [INPUT_RECORD; 2] {
        [key(code, unit, true, state), key(code, unit, false, state)]
    }

    fn typed(text: &str) -> Vec<INPUT_RECORD> {
        let code = |unit| match unit {
            0x0d => ENTER,
            0x09 => TAB,
            _ => 0,
        };
        text.encode_utf16().flat_map(|unit| press(code(unit), unit, 0)).collect()
    }

    #[test]
    fn plain_keys_are_text() {
        let records = typed("a ß漢\r\t😀.");
        assert_eq!(text_of(&records), (records.len(), "a ß漢\n\t😀.".to_owned()));
        assert_eq!(text_of(&[]), (0, String::new()));
        // One character that is still on its way.
        assert_eq!(text_of(&typed("a😀")[..3]), (2, "a".to_owned()));
    }

    #[test]
    fn keys_that_are_commands_end_the_text() {
        let other = INPUT_RECORD { EventType: FOCUS_EVENT as u16, ..Default::default() };
        for end in [
            other,
            key(ENTER, 0x0d, true, SHIFT_PRESSED),
            key(ENTER, 0x0a, true, LEFT_CTRL_PRESSED),
            key(0x56, 0x16, true, LEFT_CTRL_PRESSED),
            key(0x56, 0x76, true, LEFT_ALT_PRESSED),
            key(0x1b, 0x1b, true, 0),
            key(0x25, 0, true, 0),
            key(0x08, 0x08, true, 0),
        ] {
            let records: Vec<_> = typed("ab").into_iter().chain([end]).chain(typed("cd")).collect();
            assert_eq!(text_of(&records), (4, "ab".to_owned()));
        }
    }

    #[test]
    fn some_characters_need_more_than_one_key() {
        let mut records = vec![key(SHIFT, 0, true, SHIFT_PRESSED)];
        records.extend(press(0x41, 0x41, SHIFT_PRESSED));
        records.push(key(SHIFT, 0, false, 0));
        // AltGr and Q on a German keyboard.
        let both = LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED;
        records.extend([key(CONTROL, 0, true, LEFT_CTRL_PRESSED), key(ALT, 0, true, both)]);
        records.extend(press(0x51, 0x40, both));
        records.extend([key(CONTROL, 0, false, RIGHT_ALT_PRESSED), key(ALT, 0, false, 0)]);
        // Alt and 8364 on the number pad.
        records.push(key(ALT, 0, true, LEFT_ALT_PRESSED));
        records.extend(press(0x68, 0, LEFT_ALT_PRESSED));
        records.push(key(ALT, 0x20ac, false, 0));
        assert_eq!(text_of(&records), (records.len(), "A@€".to_owned()));
    }
}
