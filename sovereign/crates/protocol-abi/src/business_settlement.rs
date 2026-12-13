pub const DRAIN_PREFIX: [u8; 8] = *b"WMSVD001";
pub const ENGINE_DRAIN_PREFIX: [u8; 8] = *b"WMSVDENG";
pub const DRAIN_OPERATION: u16 = 3;
pub const DRAIN_PAYLOAD_LEN: usize = 16;
pub const DRAIN_ACCOUNT_COUNT: usize = 13;
pub const ENGINE_DRAIN_ACCOUNT_COUNT: usize = 11;

pub const PAGE_PREFIX: [u8; 8] = *b"WMSVP001";
pub const ENGINE_PAGE_PREFIX: [u8; 8] = *b"WMSVPENG";
pub const PAGE_PAYLOAD_LEN: usize = 12;
pub const PAGE_ACCOUNT_COUNT: usize = 8;
pub const ENGINE_PAGE_ACCOUNT_COUNT: usize = 6;

pub const FINALIZE_PREFIX: [u8; 8] = *b"WMSVF001";
pub const ENGINE_FINALIZE_PREFIX: [u8; 8] = *b"WMSVFENG";
pub const FINALIZE_OPERATION: u16 = 4;
pub const FINALIZE_PAYLOAD_LEN: usize = 16;
pub const FINALIZE_ACCOUNT_COUNT: usize = 14;
pub const ENGINE_FINALIZE_ACCOUNT_COUNT: usize = 12;
pub const FINALIZE_CLOSED_ROLES: [usize; 7] = [1, 2, 3, 4, 5, 8, 9];
pub const ENGINE_FINALIZE_CLOSED_ROLES: [usize; 4] = [3, 4, 5, 9];

pub const fn finalize_writable(role: usize) -> bool {
    matches!(role, 0..=5 | 7..=9)
}

pub const fn page_writable(role: usize) -> bool {
    role <= 3
}

pub const fn drain_writable(role: usize) -> bool {
    matches!(role, 0..=4 | 6)
}
