use std::sync::atomic::{AtomicU16, Ordering};

use mirajazz::{error::MirajazzError, types::DeviceInput};

use crate::mappings::KEY_COUNT;

// Logical row-major OpenDeck index (0..14: top-left=0 .. bottom-right=14)
// -> 0-based wire index passed to mirajazz::send_image (mirajazz adds +1 -> 1..15).
// Matches Mirabox 293 / 293V2 coraToWireImage: [11..15, 6..10, 1..5].
const OPENDECK_TO_WIRE_IMAGE: [u8; KEY_COUNT] = [
    10, 11, 12, 13, 14, // top row -> wire 11..15
    5, 6, 7, 8, 9, // middle row -> wire 6..10
    0, 1, 2, 3, 4, // bottom row -> wire 1..5
];

static HELD_MASK: AtomicU16 = AtomicU16::new(0);

pub fn opendeck_to_device(key: u8) -> u8 {
    if (key as usize) < KEY_COUNT {
        OPENDECK_TO_WIRE_IMAGE[key as usize]
    } else {
        key
    }
}

pub fn device_to_opendeck(wire_code: u8) -> Option<usize> {
    if wire_code == 0 || (wire_code as usize) > KEY_COUNT {
        return None;
    }
    // Wire input codes 1..15 map directly to row-major OpenDeck index 0..14
    Some((wire_code - 1) as usize)
}

pub fn reset_held_state() {
    HELD_MASK.store(0, Ordering::Release);
}

pub fn process_input(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    log::info!("Input wire_code={}, state=0x{:02X}", input, state);

    if input == 0 {
        HELD_MASK.store(0, Ordering::Release);
        return Ok(DeviceInput::ButtonStateChange(vec![false; KEY_COUNT]));
    }

    let Some(idx) = device_to_opendeck(input) else {
        return Err(MirajazzError::BadData);
    };

    let bit = 1u16 << idx;
    let mask = if state != 0 {
        HELD_MASK.fetch_or(bit, Ordering::AcqRel) | bit
    } else {
        HELD_MASK.fetch_and(!bit, Ordering::AcqRel) & !bit
    };

    let buttons = (0..KEY_COUNT).map(|i| (mask & (1u16 << i)) != 0).collect();
    Ok(DeviceInput::ButtonStateChange(buttons))
}
