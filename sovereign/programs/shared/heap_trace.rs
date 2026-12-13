use solana_program_entrypoint::{BumpAllocator, HEAP_LENGTH};
use std::alloc::{GlobalAlloc, Layout};

struct TracedAllocator {
    inner: BumpAllocator,
}

impl TracedAllocator {
    unsafe fn remaining(&self) -> usize {
        let cursor = unsafe { (self.inner.start as *const usize).read() };
        let cursor = if cursor == 0 {
            self.inner.start + self.inner.len
        } else {
            cursor
        };
        cursor - self.inner.start - std::mem::size_of::<usize>()
    }
}

unsafe impl GlobalAlloc for TracedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { self.inner.alloc(layout) };
        #[cfg(target_os = "solana")]
        if layout.size() >= 512 || pointer.is_null() {
            solana_program::log::sol_log_64(
                0x48454150,
                layout.size() as u64,
                layout.align() as u64,
                unsafe { self.remaining() } as u64,
                u64::from(!pointer.is_null()),
            );
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { self.inner.dealloc(pointer, layout) };
    }
}

#[cfg(target_os = "solana")]
#[global_allocator]
static ALLOCATOR: TracedAllocator = TracedAllocator {
    inner: BumpAllocator {
        start: solana_program_entrypoint::HEAP_START_ADDRESS as usize,
        len: HEAP_LENGTH,
    },
};

#[cfg(target_os = "solana")]
pub(super) fn process_instruction(
    program_id: &solana_pubkey::Pubkey,
    accounts: &[solana_account_info::AccountInfo<'_>],
    data: &[u8],
) -> solana_program_error::ProgramResult {
    let result = crate::process_instruction(program_id, accounts, data);
    // The bump allocator never reclaims storage, including allocations below the log threshold.
    solana_program::log::sol_log_64(
        0x48454e44,
        HEAP_LENGTH as u64,
        std::mem::size_of::<usize>() as u64,
        unsafe { ALLOCATOR.remaining() } as u64,
        u64::from(result.is_ok()),
    );
    result
}

#[test]
fn traced_allocator_matches_sdk_allocations_reallocations_and_exhaustion() {
    #[repr(align(64))]
    struct Arena([u8; HEAP_LENGTH]);
    let mut original_arena = Arena([0; HEAP_LENGTH]);
    let mut traced_arena = Arena([0; HEAP_LENGTH]);
    let original = unsafe { BumpAllocator::new(&mut original_arena.0) };
    let traced = TracedAllocator {
        inner: unsafe { BumpAllocator::new(&mut traced_arena.0) },
    };
    for (size, alignment) in [(512, 8), (3, 1), (4096, 64), (165, 8), (1024, 16)] {
        let layout = Layout::from_size_align(size, alignment).unwrap();
        let original_pointer = unsafe { original.alloc(layout) };
        let traced_pointer = unsafe { traced.alloc(layout) };
        assert!(!original_pointer.is_null() && !traced_pointer.is_null());
        assert_eq!(
            original_pointer as usize - original.start,
            traced_pointer as usize - traced.inner.start
        );
        unsafe {
            original_pointer.write_bytes(0x5a, size);
            traced_pointer.write_bytes(0x5a, size);
        }
        let original_grown = unsafe { original.realloc(original_pointer, layout, size * 2) };
        let traced_grown = unsafe { traced.realloc(traced_pointer, layout, size * 2) };
        assert!(!original_grown.is_null() && !traced_grown.is_null());
        assert_eq!(
            original_grown as usize - original.start,
            traced_grown as usize - traced.inner.start
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(traced_grown, size) },
            &vec![0x5a; size]
        );
        let remaining = unsafe { traced.remaining() };
        assert_eq!(
            remaining,
            original_grown as usize - original.start - std::mem::size_of::<usize>()
        );
        let grown_layout = Layout::from_size_align(size * 2, alignment).unwrap();
        unsafe {
            original.dealloc(original_grown, grown_layout);
            traced.dealloc(traced_grown, grown_layout);
        }
        assert_eq!(unsafe { traced.remaining() }, remaining);
    }
    let oversized = Layout::from_size_align(HEAP_LENGTH, 8).unwrap();
    let remaining = unsafe { traced.remaining() };
    assert!(unsafe { original.alloc(oversized) }.is_null());
    assert!(unsafe { traced.alloc(oversized) }.is_null());
    assert_eq!(unsafe { traced.remaining() }, remaining);
}
