package main

import (
	"fmt"
	"os"

	"golang.org/x/sys/unix"
)

func hiddenMobileFolder(os.FileInfo) bool { return false }

func mobileFolderIdentity(path string) (string, error) {
	var stat unix.Statx_t
	const required = unix.STATX_INO | unix.STATX_BTIME | unix.STATX_TYPE
	if err := unix.Statx(unix.AT_FDCWD, path, unix.AT_SYMLINK_NOFOLLOW, required, &stat); err != nil {
		return "", err
	}
	if stat.Mask&required != required || stat.Mode&unix.S_IFMT != unix.S_IFDIR {
		return "", os.ErrInvalid
	}
	return fmt.Sprintf("%d:%d:%d:%d:%d", stat.Dev_major, stat.Dev_minor, stat.Ino, stat.Btime.Sec, stat.Btime.Nsec), nil
}
