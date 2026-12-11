// SPDX-License-Identifier: Apache-2.0
//! Fast ZFS user/group quota and dataset space helper for Samba `dfree command`.

use std::env;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::path::Path;
use std::process;
use std::ptr;

type Handle = *mut c_void;
const ZFS_TYPE_FILESYSTEM: c_int = 1;

struct LibZfs {
    // Drop::drop calls lib_fini before _lib is unloaded.
    hdl: Handle,
    lib_fini: unsafe extern "C" fn(Handle),
    path_to_zhandle:
        unsafe extern "C" fn(Handle, *const c_char, c_int) -> Handle,
    zfs_close: unsafe extern "C" fn(Handle),
    prop_get_userquota_int:
        unsafe extern "C" fn(Handle, *const c_char, *mut u64) -> c_int,
    name_to_prop: unsafe extern "C" fn(*const c_char) -> c_int,
    prop_get_int: unsafe extern "C" fn(Handle, c_int) -> u64,
    _lib: libloading::Library,
}

impl LibZfs {
    fn open() -> Result<Self, String> {
        let lib = ["libzfs.so.6", "libzfs.so.4", "libzfs.so"]
            .into_iter()
            .find_map(|name| unsafe { libloading::Library::new(name) }.ok())
            .ok_or("failed to load libzfs")?;

        macro_rules! sym {
            ($name:literal) => {
                unsafe { *lib.get($name).map_err(|e| e.to_string())? }
            };
        }

        let lib_init: unsafe extern "C" fn() -> Handle = sym!(b"libzfs_init\0");
        let mut zfs = Self {
            hdl: ptr::null_mut(),
            lib_fini: sym!(b"libzfs_fini\0"),
            path_to_zhandle: sym!(b"zfs_path_to_zhandle\0"),
            zfs_close: sym!(b"zfs_close\0"),
            prop_get_userquota_int: sym!(b"zfs_prop_get_userquota_int\0"),
            name_to_prop: sym!(b"zfs_name_to_prop\0"),
            prop_get_int: sym!(b"zfs_prop_get_int\0"),
            _lib: lib,
        };

        zfs.hdl = unsafe { lib_init() };
        if zfs.hdl.is_null() {
            return Err("libzfs_init failed".into());
        }
        Ok(zfs)
    }

    fn space(&self, target: &str, user: &str) -> Result<(u64, u64), String> {
        let resolved = fs::canonicalize(target).map_or_else(
            |_| target.into(),
            |p| p.to_string_lossy().into_owned(),
        );
        let c_target = CString::new(resolved).map_err(|e| e.to_string())?;

        let zhp = unsafe {
            (self.path_to_zhandle)(
                self.hdl,
                c_target.as_ptr(),
                ZFS_TYPE_FILESYSTEM,
            )
        };
        if zhp.is_null() {
            return Err(format!("failed to open ZFS dataset for '{target}'"));
        }

        let uq = |prop: &str| -> Option<u64> {
            let mut val = 0u64;
            let rc = unsafe {
                (self.prop_get_userquota_int)(
                    zhp,
                    CString::new(prop).ok()?.as_ptr(),
                    &mut val,
                )
            };
            (rc == 0 && val > 0).then_some(val)
        };

        let prop = |name: &CStr| unsafe {
            (self.prop_get_int)(zhp, (self.name_to_prop)(name.as_ptr()))
        };

        // ZFS `available` already accounts for dataset quota, refquota,
        // ancestor quotas, and pool free space.
        let avail = prop(c"available");
        let result = uq(&format!("userquota@{user}"))
            .map(|q| (q, uq(&format!("userused@{user}")).unwrap_or(0)))
            .or_else(|| {
                let grp = primary_group(user)?;
                let q = uq(&format!("groupquota@{grp}"))?;
                Some((q, uq(&format!("groupused@{grp}")).unwrap_or(0)))
            })
            .map_or_else(
                || {
                    let total = match prop(c"quota") {
                        0 => prop(c"used").saturating_add(avail),
                        q => q,
                    };
                    (total, avail)
                },
                |(q, u)| (q, q.saturating_sub(u).min(avail)),
            );

        unsafe { (self.zfs_close)(zhp) };
        Ok(result)
    }
}

impl Drop for LibZfs {
    fn drop(&mut self) {
        if !self.hdl.is_null() {
            unsafe { (self.lib_fini)(self.hdl) };
        }
    }
}

fn current_user() -> Result<String, String> {
    unsafe {
        let uid = libc::geteuid();
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_name.is_null() {
            return Err(format!("cannot resolve username for uid {uid}"));
        }
        Ok(CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned())
    }
}

fn primary_group(user: &str) -> Option<String> {
    unsafe {
        let pw = libc::getpwnam(CString::new(user).ok()?.as_ptr());
        let gr = (!pw.is_null()).then(|| libc::getgrgid((*pw).pw_gid))?;
        (!gr.is_null() && !(*gr).gr_name.is_null()).then(|| {
            CStr::from_ptr((*gr).gr_name).to_string_lossy().into_owned()
        })
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    let prog = args.first().map(String::as_str).unwrap_or("zfs-dfree");

    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage: {prog} [username] [dataset_or_path]\n\
             Samba dfree helper using OpenZFS libzfs directly.\n\
             With no args or a directory path, uses geteuid() and that path.\n\
             Output: <total_1k_blocks> <avail_1k_blocks> 1024"
        );
        return Ok(());
    }

    let (user, target) = match &args[1..] {
        [] => (current_user()?, "."),
        [p] if p == "." || Path::new(p).is_dir() => {
            (current_user()?, p.as_str())
        }
        [u] => {
            return Err(format!(
                "missing dataset/path for user '{u}'; see '{prog} --help'"
            ));
        }
        [u, p, ..] => (u.clone(), p.as_str()),
    };

    let (total, avail) = LibZfs::open()?.space(target, &user)?;
    println!("{} {} 1024", total / 1024, avail / 1024);
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("zfs-dfree: {e}");
        process::exit(1);
    }
}
