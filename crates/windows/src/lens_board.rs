//! Switching the USB port of the Odyssey's lens board off and on: what
//! unplugging the board and plugging it in again does, without reaching
//! into the monitor.
//!
//! It is the cure for a board that lets its serial port be opened and
//! refuses the port's settings (see `any2odyssey_core::lens_link`): Samsung's
//! 3D service then fails at it for as long as the board stays on the bus.
//! Windows' own "restart device" did not do when it was tried: the device
//! was not restarted, with the service running (it has the port open for
//! twenty of every twenty-four seconds) or stopped, and was left marked as
//! waiting for a reboot. A port that is cycled takes the device off the bus
//! whoever holds it.
//!
//! The request goes to the hub the board is on and needs an administrator:
//! `--reset-lens-board` is what the controls start with that right (from the
//! copy in Samsung's folder, which only an administrator can replace). It
//! takes no argument and reads no file. The board is found by its USB id
//! alone, so that nothing a program of the user could write decides which
//! port is cycled.

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Registry_PropertyW, CM_Get_Device_IDW, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Parent, CM_Locate_DevNodeW, CM_DRP_ADDRESS, CM_GETIDLIST_FILTER_ENUMERATOR,
    CM_GETIDLIST_FILTER_PRESENT, CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_LOCATE_DEVNODE_NORMAL,
    CR_SUCCESS,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::IO::DeviceIoControl;

use crate::win;

/// The lens board's USB id as Windows writes it at the start of the
/// device's instance id (seen on a G90XF: `USB\VID_354B&PID_0116\<serial>`).
/// The Linux set-up finds the board by the same two numbers. The serial
/// port is a function of this device (`...&MI_00\...`), which is not it.
pub const LENS_BOARD_ID_PREFIX: &str = r"USB\VID_354B&PID_0116\";

/// The interface every USB hub offers its own requests on.
const USB_HUB_INTERFACE: GUID = GUID::from_u128(0xf18a0e88_c30c_11d0_8815_00a0c906bed8);
/// `IOCTL_USB_HUB_CYCLE_PORT`: `CTL_CODE(FILE_DEVICE_USB, 273, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
const IOCTL_USB_HUB_CYCLE_PORT: u32 = 0x0022_0444;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// `USB_CYCLE_PORT_PARAMS`.
#[repr(C)]
struct CyclePortParams {
    connection_index: u32,
    status_returned: u32,
}

/// Why the port was not cycled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetError {
    /// No lens board is on the bus (the monitor's USB cable, or a monitor
    /// that is asleep).
    NotFound,
    /// Windows refused the request: it takes an administrator.
    NotAllowed,
    /// Anything else, in words.
    Failed(String),
}

impl ResetError {
    /// The exit code of `--reset-lens-board` for this error; see [`exit`].
    pub fn exit_code(&self) -> i32 {
        match self {
            ResetError::NotFound => exit::NOT_FOUND,
            ResetError::NotAllowed => exit::NOT_ALLOWED,
            ResetError::Failed(_) => exit::FAILED,
        }
    }
}

impl std::fmt::Display for ResetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResetError::NotFound => f.write_str(exit::describe(exit::NOT_FOUND)),
            ResetError::NotAllowed => f.write_str(exit::describe(exit::NOT_ALLOWED)),
            ResetError::Failed(why) => write!(f, "{} ({why})", exit::describe(exit::FAILED)),
        }
    }
}

/// Exit codes of `--reset-lens-board`. The controls, which start it as an
/// administrator and can read nothing else of it, say the same words.
pub mod exit {
    pub const DONE: i32 = 0;
    pub const NOT_FOUND: i32 = 20;
    pub const NOT_ALLOWED: i32 = 21;
    pub const FAILED: i32 = 22;

    pub fn describe(code: i32) -> &'static str {
        match code {
            DONE => "The lens board's USB port was switched off and on.",
            NOT_FOUND => "The Odyssey's lens board is not on a USB port of this PC. Check the monitor's USB cable and that the monitor is on.",
            NOT_ALLOWED => "Windows did not allow the lens board's USB port to be switched off and on: that takes an administrator.",
            _ => "The lens board's USB port could not be switched off and on.",
        }
    }
}

/// Where a lens board is: its hub's interface path and its port there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub hub: String,
    pub port: u32,
}

/// The strings of a list as Windows returns them: each ends with a NUL, the
/// list with one more.
fn strings(list: &[u16]) -> Vec<String> {
    list.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Whether `instance_id` is a lens board itself, and not one of its
/// functions or another device.
fn is_lens_board(instance_id: &str) -> bool {
    instance_id.len() > LENS_BOARD_ID_PREFIX.len()
        && instance_id.is_char_boundary(LENS_BOARD_ID_PREFIX.len())
        && instance_id[..LENS_BOARD_ID_PREFIX.len()].eq_ignore_ascii_case(LENS_BOARD_ID_PREFIX)
}

fn failed(what: &str, code: u32) -> ResetError {
    ResetError::Failed(format!("{what}: configuration manager error {code}"))
}

/// The instance ids of the USB devices that are present.
fn present_usb_devices() -> Result<Vec<String>, ResetError> {
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let usb = win::wide("USB");
    // A device can arrive between the two calls; the second then says the
    // buffer is too small (26) and the size is asked for again.
    for _ in 0..4 {
        let mut len = 0u32;
        // SAFETY: `usb` is NUL-terminated and outlives both calls.
        let rc = unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(usb.as_ptr()), flags) };
        if rc != CR_SUCCESS {
            return Err(failed("listing USB devices", rc.0));
        }
        let mut list = vec![0u16; len as usize + 256];
        // SAFETY: as above; the buffer is `list` and its length.
        let rc = unsafe { CM_Get_Device_ID_ListW(PCWSTR(usb.as_ptr()), &mut list, flags) };
        match rc {
            CR_SUCCESS => return Ok(strings(&list)),
            rc if rc.0 == 26 => continue,
            rc => return Err(failed("listing USB devices", rc.0)),
        }
    }
    Err(ResetError::Failed(
        "listing USB devices: the list kept growing".into(),
    ))
}

/// Find the lens board that is present: the hub it is on and its port.
pub fn locate() -> Result<Location, ResetError> {
    let board = present_usb_devices()?
        .into_iter()
        .find(|id| is_lens_board(id))
        .ok_or(ResetError::NotFound)?;
    let board_wide = win::wide(&board);
    let mut node = 0u32;
    // SAFETY: a NUL-terminated id and a place for the answer.
    let rc = unsafe {
        CM_Locate_DevNodeW(
            &mut node,
            PCWSTR(board_wide.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    };
    if rc != CR_SUCCESS {
        // Gone since it was listed.
        return Err(ResetError::NotFound);
    }
    let mut port = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the buffer is `port`, four bytes, as `size` says.
    let rc = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            node,
            CM_DRP_ADDRESS,
            None,
            Some((&raw mut port).cast()),
            &mut size,
            0,
        )
    };
    if rc != CR_SUCCESS || port == 0 {
        return Err(failed("reading the lens board's port number", rc.0));
    }
    let mut hub_node = 0u32;
    // SAFETY: a place for the answer and the node found above.
    let rc = unsafe { CM_Get_Parent(&mut hub_node, node, 0) };
    if rc != CR_SUCCESS {
        return Err(failed("finding the lens board's hub", rc.0));
    }
    let mut hub_id = [0u16; 512];
    // SAFETY: the buffer is `hub_id` and its length.
    let rc = unsafe { CM_Get_Device_IDW(hub_node, &mut hub_id, 0) };
    if rc != CR_SUCCESS {
        return Err(failed("reading the hub's id", rc.0));
    }
    let mut len = 0u32;
    // SAFETY: `hub_id` is NUL-terminated (it was zeroed and is longer than
    // any instance id) and outlives both calls.
    let rc = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut len,
            &USB_HUB_INTERFACE,
            PCWSTR(hub_id.as_ptr()),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if rc != CR_SUCCESS {
        return Err(failed("finding the hub's interface", rc.0));
    }
    let mut list = vec![0u16; len as usize + 1];
    // SAFETY: as above; the buffer is `list` and its length.
    let rc = unsafe {
        CM_Get_Device_Interface_ListW(
            &USB_HUB_INTERFACE,
            PCWSTR(hub_id.as_ptr()),
            &mut list,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if rc != CR_SUCCESS {
        return Err(failed("finding the hub's interface", rc.0));
    }
    // What the board is on is a hub or it is nothing this can cycle.
    let hub = strings(&list)
        .into_iter()
        .next()
        .ok_or_else(|| ResetError::Failed("the lens board is not on a USB hub".into()))?;
    Ok(Location { hub, port })
}

/// Whether this process runs with an administrator's rights. `None` when
/// Windows would not say.
fn elevated() -> Option<bool> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle of this process and a place for the token.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: the buffer is `elevation`, of the size given.
    let asked = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size,
            &mut size,
        )
    };
    // SAFETY: the token opened above, closed once.
    let _ = unsafe { CloseHandle(token) };
    asked.ok().map(|()| elevation.TokenIsElevated != 0)
}

/// Whether a request the hub turned down with `error` was turned down for
/// want of an administrator's rights. Windows says "access denied" for
/// that in some places. The hub driver does not: it lets anyone open the
/// hub and answers the request itself with error 31, "a device attached to
/// the system is not functioning", which is also what it answers when the
/// request cannot be carried out. Asked without the rights, that is the
/// reason either way.
fn for_want_of_rights(error: &windows::core::Error, elevated: Option<bool>) -> bool {
    error.code() == ERROR_ACCESS_DENIED.to_hresult() || elevated == Some(false)
}

/// Switch port `location.port` of the hub off and on.
fn cycle(location: &Location) -> Result<(), ResetError> {
    let denied = |e: &windows::core::Error| for_want_of_rights(e, elevated());
    let path = win::wide(&location.hub);
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let hub = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| {
        if denied(&e) {
            ResetError::NotAllowed
        } else {
            ResetError::Failed(format!("opening the hub: {e}"))
        }
    })?;
    let mut params = CyclePortParams {
        connection_index: location.port,
        status_returned: 0,
    };
    let size = std::mem::size_of::<CyclePortParams>() as u32;
    let mut returned = 0u32;
    // SAFETY: one buffer of `size` bytes for the request and its answer, as
    // the request is defined; `hub` is the handle opened above.
    let result = unsafe {
        DeviceIoControl(
            hub,
            IOCTL_USB_HUB_CYCLE_PORT,
            Some((&raw const params).cast()),
            size,
            Some((&raw mut params).cast()),
            size,
            Some(&mut returned),
            None,
        )
    };
    // SAFETY: the handle opened above, closed once.
    let _ = unsafe { CloseHandle(hub) };
    result.map_err(|e| {
        if denied(&e) {
            ResetError::NotAllowed
        } else {
            ResetError::Failed(format!(
                "the hub answered {e} (status {})",
                params.status_returned
            ))
        }
    })
}

/// Find the lens board and switch its USB port off and on. Windows takes
/// the board off the bus and finds it again within a second or two;
/// Samsung's 3D service reaches it at its next attempt, up to half a minute
/// later.
pub fn reset() -> Result<(), ResetError> {
    cycle(&locate()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_board_is_told_from_its_serial_port_and_from_other_devices() {
        assert!(is_lens_board(
            r"USB\VID_354B&PID_0116\359C63E4333830A7359C63E4333830A7"
        ));
        assert!(is_lens_board(r"usb\vid_354b&pid_0116\a2o0001"));
        for other in [
            // Its serial port, which is a function of the board.
            r"USB\VID_354B&PID_0116&MI_00\9&319BEE95&0&0000",
            // The monitor's camera, its other USB device, and a hub.
            r"USB\VID_04E8&PID_20D7\01.00.00",
            r"USB\VID_1603&PID_452A\0Y13HNQY200328T",
            r"USB\VID_05E3&PID_0608\7&63B41E3&0&4",
            // The id and nothing after it, and nothing at all.
            r"USB\VID_354B&PID_0116\",
            r"USB\VID_354B&PID_0116",
            "",
            // Not ASCII where the prefix would end.
            "USB\\VID_354B&PID_011\u{e9}\\X",
        ] {
            assert!(!is_lens_board(other), "{other}");
        }
    }

    #[test]
    fn a_list_from_windows_is_split_at_its_nuls_and_ends_at_the_empty_string() {
        let list: Vec<u16> = "USB\\A\0USB\\B\0\0left over\0".encode_utf16().collect();
        assert_eq!(strings(&list), ["USB\\A", "USB\\B"]);
        assert_eq!(strings(&[0, 0]), Vec::<String>::new());
        assert_eq!(strings(&[]), Vec::<String>::new());
    }

    #[test]
    fn a_pc_without_the_board_says_so_and_one_with_it_names_a_hub_and_a_port() {
        // Whatever this machine has. Nothing is cycled here.
        let devices = present_usb_devices().unwrap();
        assert!(devices.iter().all(|id| !id.is_empty()));
        match locate() {
            Err(ResetError::NotFound) => {
                assert!(!devices.iter().any(|id| is_lens_board(id)));
            }
            Ok(location) => {
                assert!(location.port >= 1, "{location:?}");
                assert!(location.hub.starts_with(r"\\?\"), "{location:?}");
                assert!(
                    location
                        .hub
                        .to_ascii_lowercase()
                        .ends_with("{f18a0e88-c30c-11d0-8815-00a0c906bed8}"),
                    "{location:?}"
                );
            }
            Err(other) => panic!("{other}"),
        }
    }

    #[test]
    fn every_error_has_words_and_an_exit_code_of_its_own() {
        let errors = [
            ResetError::NotFound,
            ResetError::NotAllowed,
            ResetError::Failed("the hub answered no".into()),
        ];
        let codes: Vec<i32> = errors.iter().map(ResetError::exit_code).collect();
        assert_eq!(codes, [exit::NOT_FOUND, exit::NOT_ALLOWED, exit::FAILED]);
        for (error, code) in errors.iter().zip(&codes) {
            assert_ne!(*code, exit::DONE);
            assert!(error.to_string().starts_with(exit::describe(*code)));
        }
        assert!(errors[2].to_string().ends_with("(the hub answered no)"));
        // A code this program never returns (the process was ended) reads
        // as a failure, not as done.
        assert_eq!(exit::describe(-1), exit::describe(exit::FAILED));
        // The request code as the Windows headers compute it.
        assert_eq!(IOCTL_USB_HUB_CYCLE_PORT, (0x22 << 16) | (273 << 2));
    }

    #[test]
    fn a_refusal_without_an_administrators_rights_is_reported_as_that() {
        use windows::Win32::Foundation::ERROR_GEN_FAILURE;
        let said = |code: windows::Win32::Foundation::WIN32_ERROR| {
            windows::core::Error::from_hresult(code.to_hresult())
        };
        // Seen: the hub answers error 31 to a request made without them.
        assert!(for_want_of_rights(&said(ERROR_GEN_FAILURE), Some(false)));
        assert!(for_want_of_rights(&said(ERROR_ACCESS_DENIED), Some(true)));
        assert!(for_want_of_rights(&said(ERROR_ACCESS_DENIED), None));
        // With them, or without knowing, error 31 is a failure of the request.
        assert!(!for_want_of_rights(&said(ERROR_GEN_FAILURE), Some(true)));
        assert!(!for_want_of_rights(&said(ERROR_GEN_FAILURE), None));
        // Windows says whether this process has them, whichever it is.
        assert!(elevated().is_some());
    }
}
