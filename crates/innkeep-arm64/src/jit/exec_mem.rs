// SPDX-License-Identifier: GPL-2.0-or-later
//! Executable memory for generated code.

pub struct ExecMem {
    base: *mut u8,
    size: usize,
    used: usize,
}

// SAFETY: owned by one CPU's JIT; the pointer is only ours.
unsafe impl Send for ExecMem {}

impl ExecMem {
    #[cfg(unix)]
    pub fn new(size: usize) -> Option<Self> {
        #[cfg(target_os = "macos")]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT;
        #[cfg(not(target_os = "macos"))]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        // SAFETY: a fresh anonymous mapping.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                flags,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            base: p as *mut u8,
            size,
            used: 0,
        })
    }

    #[cfg(windows)]
    pub fn new(size: usize) -> Option<Self> {
        use windows_sys::Win32::System::Memory::{
            VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
        };
        // SAFETY: a fresh allocation.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if p.is_null() {
            return None;
        }
        Some(Self {
            base: p as *mut u8,
            size,
            used: 0,
        })
    }

    /// Copies `code` in; `None` when full.
    pub fn alloc(&mut self, code: &[u8]) -> Option<*const u8> {
        let start = (self.used + 15) & !15;
        if start + code.len() > self.size {
            return None;
        }
        // SAFETY: within our mapping.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), self.base.add(start), code.len()) };
        self.used = start + code.len();
        // SAFETY: as above.
        Some(unsafe { self.base.add(start) })
    }

    pub fn reset(&mut self) {
        self.used = 0;
    }
}

impl Drop for ExecMem {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: our mapping.
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.size);
        }
        #[cfg(windows)]
        // SAFETY: our allocation.
        unsafe {
            windows_sys::Win32::System::Memory::VirtualFree(
                self.base as *mut core::ffi::c_void,
                0,
                windows_sys::Win32::System::Memory::MEM_RELEASE,
            );
        }
    }
}
