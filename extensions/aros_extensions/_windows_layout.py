from contextlib import contextmanager
import ctypes
from ctypes import wintypes
import msvcrt
import os
import stat

_GENERIC_READ = 0x80000000
_GENERIC_WRITE = 0x40000000
_FILE_LIST_DIRECTORY = 1
_FILE_READ_ATTRIBUTES = 0x80
_FILE_SHARE_READ_WRITE = 3
_CREATE_NEW = 1
_OPEN_EXISTING = 3
_OPEN_ALWAYS = 4
_FILE_FLAG_BACKUP_SEMANTICS = 0x02000000
_FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000
_FILE_ATTRIBUTE_TAG_INFO_CLASS = 9


class _AttributeTagInfo(ctypes.Structure):
    _fields_ = [("attributes", wintypes.DWORD), ("reparse_tag", wintypes.DWORD)]


_kernel = ctypes.WinDLL("kernel32", use_last_error=True)
_kernel.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
                              wintypes.LPVOID, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE]
_kernel.CreateFileW.restype = wintypes.HANDLE
_kernel.GetFileInformationByHandleEx.argtypes = [wintypes.HANDLE, ctypes.c_int,
                                              wintypes.LPVOID, wintypes.DWORD]
_kernel.GetFileInformationByHandleEx.restype = wintypes.BOOL
_kernel.CloseHandle.argtypes = [wintypes.HANDLE]
_kernel.CloseHandle.restype = wintypes.BOOL


def _open(path, access, disposition, *, directory):
    from .packages import PackageConflict
    path = os.path.abspath(path)
    if not path.startswith("\\\\?\\"):
        path = "\\\\?\\UNC\\" + path[2:] if path.startswith("\\\\") else "\\\\?\\" + path
    flags = _FILE_FLAG_OPEN_REPARSE_POINT | (_FILE_FLAG_BACKUP_SEMANTICS if directory else 0)
    handle = _kernel.CreateFileW(path, access, _FILE_SHARE_READ_WRITE, None, disposition, flags, None)
    if handle == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        info = _AttributeTagInfo()
        if not _kernel.GetFileInformationByHandleEx(
                handle, _FILE_ATTRIBUTE_TAG_INFO_CLASS, ctypes.byref(info), ctypes.sizeof(info)):
            raise ctypes.WinError(ctypes.get_last_error())
        if (info.attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
                or bool(info.attributes & stat.FILE_ATTRIBUTE_DIRECTORY) != directory):
            raise PackageConflict("extension metadata requires a real directory or regular file")
        return handle
    except BaseException:
        _kernel.CloseHandle(handle)
        raise


@contextmanager
def directory(path):
    handle = _open(path, _FILE_LIST_DIRECTORY | _FILE_READ_ATTRIBUTES, _OPEN_EXISTING, directory=True)
    try:
        yield
    finally:
        _kernel.CloseHandle(handle)


def open_metadata(path, flags):
    supported = os.O_RDONLY | os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_EXCL
    if flags & ~supported:
        raise ValueError("unsupported extension metadata open flags")
    mode = flags & (os.O_WRONLY | os.O_RDWR)
    access = _GENERIC_READ if mode == os.O_RDONLY else _GENERIC_WRITE
    if mode == os.O_RDWR:
        access |= _GENERIC_READ
    disposition = (_CREATE_NEW if flags & os.O_EXCL else _OPEN_ALWAYS) if flags & os.O_CREAT else _OPEN_EXISTING
    handle = _open(path, access, disposition, directory=False)
    try:
        return msvcrt.open_osfhandle(handle, mode | os.O_BINARY | os.O_NOINHERIT)
    except BaseException:
        _kernel.CloseHandle(handle)
        raise
