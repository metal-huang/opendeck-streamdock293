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
    // Key 0 is used by non-key command ACKs (e.g. "ACK\0\0OK\0\0\0\0"); never treat it as
    // a synthetic release-all event, otherwise holding a key during an image upload drops it.
    if input == 0 {
        log::debug!(
            "Ignoring non-key input report (wire_code=0, state=0x{:02X})",
            state
        );
        return Ok(DeviceInput::NoData);
    }

    if state > 1 {
        log::warn!(
            "Ignoring unexpected key state (wire_code={}, state=0x{:02X})",
            input,
            state
        );
        return Ok(DeviceInput::NoData);
    }

    let Some(idx) = device_to_opendeck(input) else {
        log::warn!("Ignoring out-of-range key wire_code={}", input);
        return Ok(DeviceInput::NoData);
    };

    log::info!("Input wire_code={}, state=0x{:02X}", input, state);

    let bit = 1u16 << idx;
    let mask = if state == 1 {
        HELD_MASK.fetch_or(bit, Ordering::AcqRel) | bit
    } else {
        HELD_MASK.fetch_and(!bit, Ordering::AcqRel) & !bit
    };

    let buttons = (0..KEY_COUNT).map(|i| (mask & (1u16 << i)) != 0).collect();
    Ok(DeviceInput::ButtonStateChange(buttons))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ack_key_zero_does_not_release_held_key() {
        reset_held_state();
        let down = process_input(1, 1).unwrap();
        let DeviceInput::ButtonStateChange(b) = down else {
            panic!("expected ButtonStateChange");
        };
        assert!(b[0]);

        // Command ACK with key=0 must return NoData and keep key 0 held
        let ack = process_input(0, 0).unwrap();
        assert!(matches!(ack, DeviceInput::NoData));

        // Pressing key 10 while key 1 is still held keeps BOTH held
        let both = process_input(10, 1).unwrap();
        let DeviceInput::ButtonStateChange(b2) = both else {
            panic!("expected ButtonStateChange");
        };
        assert!(b2[0] && b2[9]);

        // Releasing key 1 leaves key 10 held
        let rel1 = process_input(1, 0).unwrap();
        let DeviceInput::ButtonStateChange(b3) = rel1 else {
            panic!("expected ButtonStateChange");
        };
        assert!(!b3[0] && b3[9]);

        // Invalid state byte is ignored without touching held state
        let bad_state = process_input(10, 0x7F).unwrap();
        assert!(matches!(bad_state, DeviceInput::NoData));

        // Releasing key 10 clears all
        let rel10 = process_input(10, 0).unwrap();
        let DeviceInput::ButtonStateChange(b4) = rel10 else {
            panic!("expected ButtonStateChange");
        };
        assert!(b4.iter().all(|&x| !x));
    }
}
