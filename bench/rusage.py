"""Exact CPU time and memory of a process on macOS, from proc_pid_rusage."""
import ctypes, ctypes.util, sys

_lib = ctypes.CDLL(ctypes.util.find_library("proc") or "/usr/lib/libproc.dylib", use_errno=True)


class _TB(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


_tb = _TB()
ctypes.CDLL("/usr/lib/libSystem.dylib").mach_timebase_info(ctypes.byref(_tb))


class _RUsageV2(ctypes.Structure):
    _fields_ = [("ri_uuid", ctypes.c_uint8 * 16), ("ri_user_time", ctypes.c_uint64), ("ri_system_time", ctypes.c_uint64),
                ("ri_pkg_idle_wkups", ctypes.c_uint64), ("ri_interrupt_wkups", ctypes.c_uint64), ("ri_pageins", ctypes.c_uint64),
                ("ri_wired_size", ctypes.c_uint64), ("ri_resident_size", ctypes.c_uint64), ("ri_phys_footprint", ctypes.c_uint64),
                ("ri_proc_start_abstime", ctypes.c_uint64), ("ri_proc_exit_abstime", ctypes.c_uint64),
                ("ri_child_user_time", ctypes.c_uint64), ("ri_child_system_time", ctypes.c_uint64),
                ("ri_child_pkg_idle_wkups", ctypes.c_uint64), ("ri_child_interrupt_wkups", ctypes.c_uint64),
                ("ri_child_pageins", ctypes.c_uint64), ("ri_child_elapsed_abstime", ctypes.c_uint64),
                ("ri_diskio_bytesread", ctypes.c_uint64), ("ri_diskio_byteswritten", ctypes.c_uint64)]


def rusage(pid):
    """Return {user_s, system_s, rss_kb, footprint_kb} or None when the process is gone."""
    r = _RUsageV2()
    if _lib.proc_pid_rusage(int(pid), 2, ctypes.byref(r)) != 0:
        return None
    ns = lambda t: t * _tb.numer / _tb.denom
    return {"user_s": ns(r.ri_user_time) / 1e9, "system_s": ns(r.ri_system_time) / 1e9,
            "rss_kb": r.ri_resident_size // 1024, "footprint_kb": r.ri_phys_footprint // 1024}


if __name__ == "__main__":
    print(rusage(sys.argv[1]))
