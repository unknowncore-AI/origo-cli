"""Windows process-object protection for the Research service interpreter."""
from __future__ import annotations

import os


def protect_current_process() -> None:
    """Deny new terminate access while retaining the process's other access rules."""
    if os.name != "nt":
        return

    import ctypes
    from ctypes import wintypes

    class Trustee(ctypes.Structure):
        _fields_ = [("multiple", ctypes.c_void_p), ("operation", ctypes.c_int),
                    ("form", ctypes.c_int), ("kind", ctypes.c_int), ("sid", ctypes.c_void_p)]

    class ExplicitAccess(ctypes.Structure):
        _fields_ = [("permissions", wintypes.DWORD), ("mode", ctypes.c_int),
                    ("inheritance", wintypes.DWORD), ("trustee", Trustee)]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    security = ctypes.WinDLL("advapi32", use_last_error=True)
    pointer = ctypes.c_void_p
    output_pointer = ctypes.POINTER(pointer)
    kernel.GetCurrentProcess.argtypes = []
    kernel.GetCurrentProcess.restype = wintypes.HANDLE
    kernel.LocalFree.argtypes = [pointer]
    kernel.LocalFree.restype = pointer
    security.ConvertStringSidToSidW.argtypes = [wintypes.LPCWSTR, output_pointer]
    security.ConvertStringSidToSidW.restype = wintypes.BOOL
    security.GetSecurityInfo.argtypes = [wintypes.HANDLE, ctypes.c_int, wintypes.DWORD,
        output_pointer, output_pointer, output_pointer, output_pointer, output_pointer]
    security.GetSecurityInfo.restype = wintypes.DWORD
    security.SetEntriesInAclW.argtypes = [wintypes.ULONG, ctypes.POINTER(ExplicitAccess),
                                        pointer, output_pointer]
    security.SetEntriesInAclW.restype = wintypes.DWORD
    security.SetSecurityInfo.argtypes = [wintypes.HANDLE, ctypes.c_int, wintypes.DWORD,
                                       pointer, pointer, pointer, pointer]
    security.SetSecurityInfo.restype = wintypes.DWORD

    def checked(status):
        if status:
            raise ctypes.WinError(status)

    world, descriptor, old_acl, new_acl = pointer(), pointer(), pointer(), pointer()
    process = kernel.GetCurrentProcess()
    kernel_object, dacl_information = 6, 0x00000004
    process_terminate, process_all_access = 0x00000001, 0x001FFFFF
    deny_access, grant_access = 3, 1
    try:
        if not security.ConvertStringSidToSidW("S-1-1-0", ctypes.byref(world)):
            raise ctypes.WinError(ctypes.get_last_error())
        checked(security.GetSecurityInfo(process, kernel_object, dacl_information,
            None, None, ctypes.byref(old_acl), None, ctypes.byref(descriptor)))
        trustee = Trustee(None, 0, 0, 5, world.value)
        entries = [ExplicitAccess(process_terminate, deny_access, 0, trustee)]
        if not old_acl:
            # A NULL DACL grants all access; retain that meaning for other rights.
            entries.append(ExplicitAccess(process_all_access, grant_access, 0, trustee))
        entries = (ExplicitAccess * len(entries))(*entries)
        checked(security.SetEntriesInAclW(len(entries), entries, old_acl, ctypes.byref(new_acl)))
        checked(security.SetSecurityInfo(process, kernel_object, dacl_information,
                                        None, None, new_acl, None))
    finally:
        for allocated in (new_acl, descriptor, world):
            if allocated:
                kernel.LocalFree(allocated)
