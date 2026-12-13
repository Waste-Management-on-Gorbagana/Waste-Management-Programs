//! Separately gated game fixture ABI, not a standalone closure instruction.

pub const PREFIX: [u8; 8] = *b"WMSVC001";
pub const ENGINE_PREFIX: [u8; 8] = *b"WMSVE001";
pub const OPERATION: u16 = 2;
pub const PAYLOAD_LEN: usize = 16;
pub const ACCOUNT_COUNT: usize = 13;
pub const CLOSED_ROLES: [usize; 8] = [1, 2, 3, 4, 5, 6, 9, 10];
pub const ENGINE_CLOSED_ROLES: [usize; 5] = [3, 4, 5, 6, 10];

pub fn writable(role: usize) -> bool {
    matches!(role, 0..=6 | 8..=10)
}
