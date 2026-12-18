//! Native PSEC filesystem policy attached to the ordinary Windows process
//! launcher. Execution retains its existing pipes, ConPTY and Job Object.
//! API/ABI reference: Microsoft MXC 6cc87651, process_container/common/secenv.rs.
use super::*;
use std::sync::OnceLock;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

#[path = "windows_psec_schema/mod.rs"]
#[allow(dead_code)]
mod schema;
use schema::process_security_environment_layout as wire;

pub(super) const ATTRIBUTE_SECURITY_ENVIRONMENT: usize = 35 | 0x0002_0000;
type Create = unsafe extern "system" fn(*const u8, u32, u32, *mut HANDLE) -> i32;
type Query = unsafe extern "system" fn(*mut u64) -> i32;
type Version = unsafe extern "system" fn(u32, *mut u8, *mut u32) -> i32;
type Close = unsafe extern "system" fn(HANDLE);

struct Api {
    create: Create,
    close: Close,
    flags: u64,
}

fn load() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let name: Vec<u16> = "processmodel.dll\0".encode_utf16().collect();
        let module = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return Err(format!("load processmodel.dll: {}", io::Error::last_os_error()));
        }
        // Keep this system library loaded while the cached pointers can be used.
        let create = GetProcAddress(module, c"CreateProcessSecurityEnvironment".as_ptr().cast())
            .ok_or("CreateProcessSecurityEnvironment is unavailable")?;
        let query = GetProcAddress(module, c"QueryProcessSecurityEnvironmentSupport".as_ptr().cast())
            .ok_or("QueryProcessSecurityEnvironmentSupport is unavailable")?;
        let version = GetProcAddress(module, c"IsProcessSecurityEnvironmentVersionSupported".as_ptr().cast())
            .ok_or("IsProcessSecurityEnvironmentVersionSupported is unavailable")?;
        let close = GetProcAddress(module, c"CloseProcessSecurityEnvironment".as_ptr().cast())
            .ok_or("CloseProcessSecurityEnvironment is unavailable")?;
        let query: Query = std::mem::transmute(query);
        let version: Version = std::mem::transmute(version);
        let mut flags = 0u64;
        let result = query(&mut flags);
        if result < 0 {
            return Err(format!("QueryProcessSecurityEnvironmentSupport: HRESULT {result:#010x}"));
        }
        // The scoped contract preserves Internet, private network and host
        // loopback. Do not silently accept an OS that cannot express it.
        if flags & 8 == 0 {
            return Err("PSEC network ingress support is unavailable".into());
        }
        let mut available = 0u8;
        let mut minor = 0u32;
        let result = version(1, &mut available, &mut minor);
        if result < 0 || available == 0 || minor < 1 {
            return Err(format!("PSEC 1.1 unavailable: HRESULT {result:#010x}, available={available}, minor={minor}"));
        }
        Ok(Api {
            create: std::mem::transmute(create),
            close: std::mem::transmute(close),
            flags,
        })
    })
    .as_ref()
    .map_err(|error| io::Error::other(format!("Windows PSEC write_scope unavailable: {error}")).into())
}

pub(super) struct Environment {
    pub handle: HANDLE,
    close: Close,
}
impl Drop for Environment {
    fn drop(&mut self) {
        unsafe { (self.close)(self.handle) };
    }
}

/// Preserve native software reads under the caller's existing Windows ACLs.
/// The user research root remains explicit (including a mapped/UNC workspace);
/// local volume read grants cover interpreters, libraries and installed tools
/// without maintaining a separate allowlist for each scientific program.
pub(crate) fn read_roots(workspace: &Path) -> Result<Vec<PathBuf>> {
    use windows_sys::Win32::{
        Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let mut roots = vec![std::fs::canonicalize(workspace)?];
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error().into());
    }
    for index in 0..26 {
        if drives & (1 << index) == 0 {
            continue;
        }
        let path = PathBuf::from(format!("{}:\\", (b'A' + index) as char));
        let wide = wide_z(path.as_os_str())?;
        if !matches!(
            unsafe { GetDriveTypeW(wide.as_ptr()) },
            DRIVE_CDROM | DRIVE_FIXED | DRIVE_RAMDISK | DRIVE_REMOVABLE
        ) {
            continue;
        }
        match std::fs::canonicalize(path) {
            Ok(path) => {
                for entry in std::fs::read_dir(&path)? {
                    let entry = entry?;
                    match std::fs::canonicalize(entry.path()) {
                        Ok(child) => roots.push(child),
                        Err(error) if matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound)
                            || matches!(error.raw_os_error(), Some(32 | 33)) => (),
                        Err(error) => return Err(error.into()),
                    }
                }
                roots.push(path);
            }
            // A drive letter can exist without inserted removable media.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(21) => {}
            Err(error) => return Err(error.into()),
        }
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

pub(super) fn create(read_roots: &[PathBuf], write_roots: &[PathBuf], denied_roots: &[PathBuf]) -> Result<Environment> {
    let api = load()?;
    if !denied_roots.is_empty() && api.flags & 1 == 0 {
        return Err(io::Error::other("Windows PSEC filesystem deny support is unavailable").into());
    }
    let paths = |roots: &[PathBuf]| -> Result<Vec<String>> {
        roots
            .iter()
            .map(|root| {
                if !root.is_absolute() || std::fs::canonicalize(root)? != *root {
                    return Err(crate::backends::invalid(
                        "PSEC write_scope root changed identity",
                    ));
                }
                command_path(root)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| crate::backends::invalid("PSEC paths must be Unicode"))
            })
            .collect()
    };
    let spec = wire::ProcessSecurityEnvironmentT {
        version: wire::SchemaVersionT { major: 1, minor: 1 },
        capabilities: Some(
            "internetClient,privateNetworkClientServer,networkLoopback,registryRead".into(),
        ),
        fs_read_only: Some(paths(read_roots)?),
        fs_read_write: Some(paths(write_roots)?),
        fs_deny: Some(paths(denied_roots)?),
        network_policy: Some(Box::new(wire::NetworkPolicyT {
            egress: Some(Box::new(wire::EndpointPolicyT {
                default_action: wire::FilterAction::allow,
                ..Default::default()
            })),
            ingress: Some(Box::new(wire::IngressPolicyT {
                default_action: wire::FilterAction::allow,
                host_loopback: wire::FilterAction::allow,
            })),
            allowed_appcontainer_peer: Some("MXC-Loopback".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    let mut builder = flatbuffers::FlatBufferBuilder::new();
    let spec = spec.pack(&mut builder);
    wire::finish_process_security_environment_buffer(&mut builder, spec);
    let bytes = builder.finished_data();
    let count = u32::try_from(bytes.len())
        .map_err(|_| crate::backends::invalid("PSEC policy too large"))?;
    let mut handle = null_mut();
    let result = unsafe { (api.create)(bytes.as_ptr(), count, 0, &mut handle) };
    if result < 0 || handle.is_null() {
        return Err(io::Error::other(format!(
            "CreateProcessSecurityEnvironment: HRESULT {result:#010x}"
        ))
        .into());
    }
    Ok(Environment {
        handle,
        close: api.close,
    })
}
