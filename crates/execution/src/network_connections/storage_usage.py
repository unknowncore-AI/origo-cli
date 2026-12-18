import json
import os
import stat
import sys


def measure(root):
    size = count = 0
    directories = [os.scandir(root)]
    try:
        while directories:
            try:
                entry = next(directories[-1])
            except StopIteration:
                directories.pop().close()
                continue
            try:
                metadata = entry.stat(follow_symlinks=False)
                if stat.S_ISREG(metadata.st_mode):
                    size += metadata.st_size
                    count += 1
                elif stat.S_ISDIR(metadata.st_mode):
                    directories.append(os.scandir(entry.path))
            except (FileNotFoundError, NotADirectoryError):
                continue
    finally:
        for directory in directories:
            directory.close()
    return size, count


print(json.dumps([measure('/usage/' + str(index)) for index in range(int(sys.argv[1]))]))
