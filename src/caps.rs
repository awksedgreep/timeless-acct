//! Giving up the capabilities a binary was granted, where they are not
//! needed.
//!
//! File capabilities (`setcap ...+ep`) are held by everyone who runs the
//! binary, for whatever they run it to do. The collector needs them to see
//! every process; the readers do not, and with `CAP_DAC_READ_SEARCH` a
//! reader would open any store on the host, whoever it belongs to, and so
//! would a collector pointed at a `/proc` of the user's own making. Those
//! give them up before they do anything else.

use std::io;

const VERSION_3: u32 = 0x2008_0522;

#[repr(C)]
struct Header {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Data {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Whether this process holds any capability, effective or permitted.
pub fn held() -> io::Result<bool> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: a version 3 header and the two data words it describes.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_capget,
            &mut header as *mut Header,
            data.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(data.iter().any(|d| d.effective != 0 || d.permitted != 0))
}

/// Give up every capability, for good: the effective, permitted and
/// inheritable sets are emptied, and the ambient set with the permitted.
/// Root keeps being root by its uid; this is for a binary given
/// capabilities, and for root it takes away only what a capability adds.
pub fn drop_all() -> io::Result<()> {
    if !held()? {
        return Ok(());
    }
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let data = [Data::default(); 2];
    // SAFETY: a version 3 header and the two data words it describes.
    let rc = unsafe { libc::syscall(libc::SYS_capset, &mut header as *mut Header, data.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_given_up_none_are_held() {
        // Whatever the test runner held: none afterwards, and asking again
        // is no error.
        std::thread::spawn(|| {
            drop_all().unwrap();
            assert!(!held().unwrap());
            drop_all().unwrap();
        })
        .join()
        .unwrap();
    }
}
