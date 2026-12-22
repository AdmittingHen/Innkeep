// SPDX-License-Identifier: GPL-2.0-or-later
//! X11 keysyms (what plain VNC key events carry) to Linux key codes, for a
//! US keyboard layout. A shifted symbol maps to the key it is on: the VNC
//! client sends the Shift key itself. Clients that support QEMU's extended
//! key event send physical keys instead, which works with any layout.

/// The key that produces `keysym` on a US keyboard.
pub fn to_key(keysym: u32) -> Option<u16> {
    // Letters: either case is the same key.
    let letters: &[u8; 26] = &[
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    match keysym {
        0x61..=0x7A => return Some(u16::from(letters[(keysym - 0x61) as usize])),
        0x41..=0x5A => return Some(u16::from(letters[(keysym - 0x41) as usize])),
        0x31..=0x39 => return Some((keysym - 0x31 + 2) as u16), // 1-9
        0xFFBE..=0xFFC7 => return Some((keysym - 0xFFBE + 59) as u16), // F1-F10
        _ => {}
    }
    let key = match keysym {
        0x30 => 11, // 0
        // Shifted digits.
        0x21 => 2,  // !
        0x40 => 3,  // @
        0x23 => 4,  // #
        0x24 => 5,  // $
        0x25 => 6,  // %
        0x5E => 7,  // ^
        0x26 => 8,  // &
        0x2A => 9,  // *
        0x28 => 10, // (
        0x29 => 11, // )
        // Punctuation, unshifted and shifted.
        0x2D | 0x5F => 12, // - _
        0x3D | 0x2B => 13, // = +
        0x5B | 0x7B => 26, // [ {
        0x5D | 0x7D => 27, // ] }
        0x3B | 0x3A => 39, // ; :
        0x27 | 0x22 => 40, // ' "
        0x60 | 0x7E => 41, // ` ~
        0x5C | 0x7C => 43, // \ |
        0x2C | 0x3C => 51, // , <
        0x2E | 0x3E => 52, // . >
        0x2F | 0x3F => 53, // / ?
        0x20 => 57,        // space
        // Editing and control keys.
        0xFF08 => 14,          // BackSpace
        0xFF09 | 0xFE20 => 15, // Tab, ISO_Left_Tab (Shift-Tab)
        0xFF0D => 28,          // Return
        0xFF1B => 1,           // Escape
        0xFFFF => 111,         // Delete
        0xFF50 => 102,         // Home
        0xFF51 => 105,         // Left
        0xFF52 => 103,         // Up
        0xFF53 => 106,         // Right
        0xFF54 => 108,         // Down
        0xFF55 => 104,         // Page Up
        0xFF56 => 109,         // Page Down
        0xFF57 => 107,         // End
        0xFF63 => 110,         // Insert
        0xFF61 => 99,          // Print
        0xFF13 => 119,         // Pause
        0xFF14 => 70,          // Scroll Lock
        0xFF67 => 127,         // Menu
        0xFFC8 => 87,          // F11
        0xFFC9 => 88,          // F12
        // Modifiers.
        0xFFE1 => 42,           // Shift_L
        0xFFE2 => 54,           // Shift_R
        0xFFE3 => 29,           // Control_L
        0xFFE4 => 97,           // Control_R
        0xFFE5 => 58,           // Caps_Lock
        0xFFE7 | 0xFFE9 => 56,  // Meta_L, Alt_L
        0xFFE8 | 0xFFEA => 100, // Meta_R, Alt_R
        0xFE03 => 100,          // ISO_Level3_Shift (AltGr)
        0xFFEB => 125,          // Super_L
        0xFFEC => 126,          // Super_R
        // Keypad.
        0xFF7F => 69,          // Num_Lock
        0xFFAF => 98,          // KP_Divide
        0xFFAA => 55,          // KP_Multiply
        0xFFAD => 74,          // KP_Subtract
        0xFFAB => 78,          // KP_Add
        0xFF8D => 96,          // KP_Enter
        0xFFAE | 0xFF9F => 83, // KP_Decimal, KP_Delete
        0xFFB7 | 0xFF95 => 71, // KP_7, KP_Home
        0xFFB8 | 0xFF97 => 72, // KP_8, KP_Up
        0xFFB9 | 0xFF9A => 73, // KP_9, KP_Page_Up
        0xFFB4 | 0xFF96 => 75, // KP_4, KP_Left
        0xFFB5 | 0xFF9D => 76, // KP_5, KP_Begin
        0xFFB6 | 0xFF98 => 77, // KP_6, KP_Right
        0xFFB1 | 0xFF9C => 79, // KP_1, KP_End
        0xFFB2 | 0xFF99 => 80, // KP_2, KP_Down
        0xFFB3 | 0xFF9B => 81, // KP_3, KP_Page_Down
        0xFFB0 | 0xFF9E => 82, // KP_0, KP_Insert
        _ => return None,
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_keys() {
        assert_eq!(to_key(u32::from(b'a')), Some(30));
        assert_eq!(to_key(u32::from(b'A')), Some(30));
        assert_eq!(to_key(u32::from(b'z')), Some(44));
        assert_eq!(to_key(u32::from(b'1')), Some(2));
        assert_eq!(to_key(u32::from(b'0')), Some(11));
        assert_eq!(to_key(u32::from(b'!')), Some(2));
        assert_eq!(to_key(u32::from(b'?')), Some(53));
        assert_eq!(to_key(0xFF0D), Some(28));
        assert_eq!(to_key(0xFFBE), Some(59));
        assert_eq!(to_key(0xFFC9), Some(88));
        assert_eq!(to_key(0x20AC), None); // €
    }
}
