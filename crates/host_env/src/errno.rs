// spell-checker:disable

/// Return the platform `strerror(errno)` message as an owned `String`.
/// Returns `None` when the runtime gives no description for `errno`.
#[cfg(any(unix, windows, target_os = "wasi"))]
#[must_use]
pub fn strerror_string(errno: i32) -> Option<String> {
    with_strerror_message(errno, |message| message.to_string_lossy().into_owned())
}

/// Decode a GNU/Linux error message in the calling thread's current locale.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn strerror_locale(errno: i32) -> Option<rustpython_wtf8::Wtf8Buf> {
    with_strerror_message(errno, |message| {
        crate::locale::decode_current_locale(message.to_bytes())
    })
}

#[cfg(any(unix, windows, target_os = "wasi"))]
fn with_strerror_message<T>(errno: i32, decode: impl FnOnce(&core::ffi::CStr) -> T) -> Option<T> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // The libc crate exposes the XSI signature on glibc. The GNU symbol
        // preserves glibc's localized messages for unknown error numbers.
        unsafe extern "C" {
            fn strerror_r(
                errno: libc::c_int,
                buffer: *mut libc::c_char,
                len: libc::size_t,
            ) -> *mut libc::c_char;
        }
        // Like CPython, use a 100-byte buffer for GNU strerror_r.
        let mut buffer = [0; 100];
        // SAFETY: This is the GNU ABI. It returns a NUL-terminated message in
        // our buffer or libc storage, consumed here before the buffer dies.
        let message = unsafe { strerror_r(errno, buffer.as_mut_ptr(), buffer.len()) };
        (!message.is_null()).then(|| decode(unsafe { core::ffi::CStr::from_ptr(message) }))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let message = unsafe { libc::strerror(errno) };
        (!message.is_null()).then(|| decode(unsafe { core::ffi::CStr::from_ptr(message) }))
    }
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub mod errors {
    pub use libc::*;
    #[cfg(windows)]
    pub use windows_sys::Win32::{
        Foundation::*,
        Networking::WinSock::{
            WSABASEERR, WSADESCRIPTION_LEN, WSAEACCES, WSAEADDRINUSE, WSAEADDRNOTAVAIL,
            WSAEAFNOSUPPORT, WSAEALREADY, WSAEBADF, WSAECANCELLED, WSAECONNABORTED,
            WSAECONNREFUSED, WSAECONNRESET, WSAEDESTADDRREQ, WSAEDISCON, WSAEDQUOT, WSAEFAULT,
            WSAEHOSTDOWN, WSAEHOSTUNREACH, WSAEINPROGRESS, WSAEINTR, WSAEINVAL,
            WSAEINVALIDPROCTABLE, WSAEINVALIDPROVIDER, WSAEISCONN, WSAELOOP, WSAEMFILE,
            WSAEMSGSIZE, WSAENAMETOOLONG, WSAENETDOWN, WSAENETRESET, WSAENETUNREACH, WSAENOBUFS,
            WSAENOMORE, WSAENOPROTOOPT, WSAENOTCONN, WSAENOTEMPTY, WSAENOTSOCK, WSAEOPNOTSUPP,
            WSAEPFNOSUPPORT, WSAEPROCLIM, WSAEPROTONOSUPPORT, WSAEPROTOTYPE,
            WSAEPROVIDERFAILEDINIT, WSAEREFUSED, WSAEREMOTE, WSAESHUTDOWN, WSAESOCKTNOSUPPORT,
            WSAESTALE, WSAETIMEDOUT, WSAETOOMANYREFS, WSAEUSERS, WSAEWOULDBLOCK, WSAID_ACCEPTEX,
            WSAID_CONNECTEX, WSAID_DISCONNECTEX, WSAID_GETACCEPTEXSOCKADDRS, WSAID_TRANSMITFILE,
            WSAID_TRANSMITPACKETS, WSAID_WSAPOLL, WSAID_WSARECVMSG, WSANO_DATA, WSANO_RECOVERY,
            WSANOTINITIALISED, WSAPROTOCOL_LEN, WSASERVICE_NOT_FOUND, WSASYS_STATUS_LEN,
            WSASYSCALLFAILURE, WSASYSNOTREADY, WSATRY_AGAIN, WSATYPE_NOT_FOUND, WSAVERNOTSUPPORTED,
        },
    };
    #[cfg(windows)]
    macro_rules! reexport_wsa {
        ($($errname:ident),*$(,)?) => {
            paste::paste! {
                $(pub const $errname: i32 = windows_sys::Win32::Networking::WinSock:: [<WSA $errname>] as i32;)*
            }
        }
    }
    #[cfg(windows)]
    reexport_wsa! {
        EADDRINUSE, EADDRNOTAVAIL, EAFNOSUPPORT, EALREADY, ECONNABORTED, ECONNREFUSED, ECONNRESET,
        EDESTADDRREQ, EDQUOT, EHOSTDOWN, EHOSTUNREACH, EINPROGRESS, EISCONN, ELOOP, EMSGSIZE,
        ENETDOWN, ENETRESET, ENETUNREACH, ENOBUFS, ENOPROTOOPT, ENOTCONN, ENOTSOCK, EOPNOTSUPP,
        EPFNOSUPPORT, EPROTONOSUPPORT, EPROTOTYPE, EREMOTE, ESHUTDOWN, ESOCKTNOSUPPORT, ESTALE,
        ETIMEDOUT, ETOOMANYREFS, EUSERS, EWOULDBLOCK,
        // TODO: EBADF should be here once winerrs are translated to errnos but it messes up some things atm
    }
}
