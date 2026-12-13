//! WASI preview 1 imports for formatter runtimes. There are no host file
//! descriptors, preopened directories, environment variables or blocking waits.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::{Caller, HostState, Linker, WASI, guest_memory};

const BADF: i32 = 8;
const INVAL: i32 = 28;
const NOSYS: i32 = 52;

pub(super) fn link(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.func_wrap(WASI, "environ_get", |_: i32, _: i32| 0)?;
    linker.func_wrap(
        WASI,
        "environ_sizes_get",
        |mut caller: Caller<'_, HostState>, count: u32, size: u32| -> wasmtime::Result<i32> {
            let memory = guest_memory(&mut caller)?;
            for ptr in [count, size] {
                memory.write(&mut caller, ptr as usize, &[0; 4])?;
            }
            Ok(0)
        },
    )?;
    let origin = Instant::now();
    linker.func_wrap(
        WASI,
        "clock_time_get",
        move |mut caller: Caller<'_, HostState>,
              clock: i32,
              _: i64,
              ptr: u32|
              -> wasmtime::Result<i32> {
            let elapsed = match clock {
                0 => SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default(),
                1 => origin.elapsed(),
                _ => return Ok(INVAL),
            };
            let nanos = (elapsed.as_millis() as u64).saturating_mul(1_000_000);
            guest_memory(&mut caller)?.write(&mut caller, ptr as usize, &nanos.to_le_bytes())?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        WASI,
        "random_get",
        |mut caller: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<i32> {
            // Host calls aren't interrupted by the guest's epoch deadline.
            if len > 65536 {
                return Ok(INVAL);
            }
            let start = ptr as usize;
            let bytes = guest_memory(&mut caller)?
                .data_mut(&mut caller)
                .get_mut(start..start.saturating_add(len as usize))
                .ok_or_else(|| wasmtime::Error::msg("random_get: buffer outside memory"))?;
            getrandom::getrandom(bytes).map_err(|_| wasmtime::Error::msg("random_get failed"))?;
            Ok(0)
        },
    )?;
    linker.func_wrap(WASI, "proc_exit", |code: i32| -> wasmtime::Result<()> {
        Err(wasmtime::Error::msg(format!(
            "plugin exited with status {code}"
        )))
    })?;
    linker.func_wrap(WASI, "sched_yield", || 0)?;
    linker.func_wrap(WASI, "poll_oneoff", |_: i32, _: i32, _: i32, _: i32| NOSYS)?;
    for name in ["fd_close", "fd_sync"] {
        linker.func_wrap(WASI, name, |_: i32| BADF)?;
    }
    for name in [
        "fd_fdstat_get",
        "fd_fdstat_set_flags",
        "fd_filestat_get",
        "fd_prestat_get",
    ] {
        linker.func_wrap(WASI, name, |_: i32, _: i32| BADF)?;
    }
    for name in ["fd_prestat_dir_name", "path_unlink_file"] {
        linker.func_wrap(WASI, name, |_: i32, _: i32, _: i32| BADF)?;
    }
    for name in ["fd_pread", "fd_pwrite", "fd_readdir"] {
        linker.func_wrap(WASI, name, |_: i32, _: i32, _: i32, _: i64, _: i32| BADF)?;
    }
    linker.func_wrap(WASI, "fd_filestat_set_size", |_: i32, _: i64| BADF)?;
    linker.func_wrap(WASI, "fd_advise", |_: i32, _: i64, _: i64, _: i32| BADF)?;
    linker.func_wrap(WASI, "fd_seek", |_: i32, _: i64, _: i32, _: i32| BADF)?;
    linker.func_wrap(WASI, "fd_read", |_: i32, _: i32, _: i32, _: i32| BADF)?;
    linker.func_wrap(
        WASI,
        "path_filestat_get",
        |_: i32, _: i32, _: i32, _: i32, _: i32| BADF,
    )?;
    linker.func_wrap(
        WASI,
        "path_readlink",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i32| BADF,
    )?;
    linker.func_wrap(
        WASI,
        "path_open",
        |_: i32, _: i32, _: i32, _: i32, _: i32, _: i64, _: i64, _: i32, _: i32| BADF,
    )?;
    Ok(())
}
