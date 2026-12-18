import os
import re


def _resource_text(path):
    try:
        with open(path) as stream:
            return stream.read().strip()
    except OSError:
        return ''


def _resource_path(value):
    return re.sub(r'\\([0-7]{3})', lambda match: chr(int(match[1], 8)), value)


def _resource_cgroups(proc_root):
    groups = {}
    for line in _resource_text(os.path.join(proc_root, 'self/cgroup')).splitlines():
        parts = line.split(':', 2)
        if len(parts) == 3:
            for controller in parts[1].split(','):
                groups[controller] = parts[2]
    for line in _resource_text(os.path.join(proc_root, 'self/mountinfo')).splitlines():
        fields = line.split()
        try:
            separator = fields.index('-')
            kind = fields[separator + 1]
            root, mount = map(_resource_path, fields[3:5])
            root, mount = os.path.normpath(root), os.path.normpath(mount)
            controllers = fields[separator + 3].split(',')
        except (ValueError, IndexError):
            continue
        if kind == 'cgroup2':
            controllers = ['']
        elif kind != 'cgroup':
            continue
        for controller in controllers:
            if controller not in ('', 'cpu', 'memory') or controller not in groups:
                continue
            group = groups[controller]
            if group == '/':
                relative = '.'
            else:
                relative = os.path.relpath(group, root)
                if relative == '..' or relative.startswith('../'):
                    continue
            current = os.path.normpath(os.path.join(mount, relative))
            while True:
                yield kind, controller, current
                if current == mount:
                    break
                current = os.path.dirname(current)


def _resource_capacity(logical_cpus, memory_bytes, proc_root='/proc'):
    cpu_cores = float(logical_cpus) if logical_cpus else None
    for kind, controller, path in _resource_cgroups(proc_root):
        if kind == 'cgroup2' or controller == 'cpu':
            values = (_resource_text(os.path.join(path, 'cpu.max')).split() if kind == 'cgroup2'
                      else [_resource_text(os.path.join(path, name))
                            for name in ('cpu.cfs_quota_us', 'cpu.cfs_period_us')])
            try:
                quota, period = map(int, values)
                if quota > 0 and period > 0:
                    limit = quota / period
                    cpu_cores = min(cpu_cores, limit) if cpu_cores is not None else limit
            except ValueError:
                pass
        if kind == 'cgroup2' or controller == 'memory':
            name = 'memory.max' if kind == 'cgroup2' else 'memory.limit_in_bytes'
            try:
                limit = int(_resource_text(os.path.join(path, name)))
                if limit >= 0:
                    memory_bytes = min(memory_bytes, limit) if memory_bytes is not None else limit
            except ValueError:
                pass
    return {'logical_cpus': logical_cpus, 'cpu_cores': cpu_cores, 'memory_bytes': memory_bytes}


def remote_resources():
    try:
        logical_cpus = len(os.sched_getaffinity(0))
    except (AttributeError, OSError):
        logical_cpus = os.cpu_count()
    try:
        memory_bytes = os.sysconf('SC_PAGE_SIZE') * os.sysconf('SC_PHYS_PAGES')
    except (ValueError, OSError):
        memory_bytes = None
    return _resource_capacity(logical_cpus, memory_bytes)
