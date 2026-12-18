"""Python environment verification on the SSH host, before its actual spawn."""
import hashlib, json, os, shutil, stat, subprocess, tempfile


def environment_file(path, expected, cap, keep=False):
    if not stat.S_ISREG(os.stat(path).st_mode):
        raise ValueError('environment material must be a regular file')
    digest = hashlib.sha256(); size = 0; retained = []
    with open(path, 'rb') as source:
        if os.fstat(source.fileno()).st_size > cap:
            raise ValueError('environment material exceeds its size limit')
        while True:
            block = source.read(65536)
            if not block: break
            size += len(block)
            if size > cap: raise ValueError('environment material exceeds its size limit')
            digest.update(block)
            if keep: retained.append(block)
    if digest.hexdigest() != expected:
        raise ValueError('environment material digest changed: ' + path)
    return b''.join(retained)


def verify_environment(definition, reference, workspace):
    digest = hashlib.sha256(json.dumps({'format_version': 1, 'definition': definition},
        sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()).hexdigest()
    if reference != {'id': definition['id'], 'version': definition['version'], 'manifest_sha256': digest}:
        raise ValueError('saved environment definition does not match the request')
    if definition['kind'] != 'python': raise ValueError('SSH environment must be Python')
    manifest = json.loads(environment_file(definition['receipt_path'], definition['receipt_sha256'], 1024*1024, True))
    if manifest.get('format_version') != 1 or manifest.get('kind') not in ('python-environment', 'python-project-extension'):
        raise ValueError('Python environment requires a format 1 python-environment or python-project-extension receipt')
    python = manifest.get('extension_python', '')
    if not os.path.isabs(python) or os.path.basename(os.path.dirname(python)) != 'bin':
        raise ValueError('extension_python must retain its absolute POSIX venv path')
    environment_file(definition['lock_path'], definition['lock_sha256'], 32*1024*1024)
    environment_file(python, definition['python_sha256'], 128*1024*1024)
    probe = "import json,sys,sysconfig;print(json.dumps(dict(prefix=sys.prefix,python=sys.version,implementation=sys.implementation.name,abi=sysconfig.get_config_var('SOABI'),platform=sysconfig.get_platform())))"
    env = {k:v for k,v in os.environ.items() if k in ('PATH','LANG','LC_ALL','TZ')}
    env['HOME'] = workspace
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        result = subprocess.run([python, '-I', '-B', '-c', probe], env=env, stdout=out, stderr=err, timeout=10)
        if result.returncode or out.tell() > 65536: raise ValueError('selected Python environment probe failed')
        out.seek(0); actual = json.load(out)
    root = os.path.dirname(os.path.dirname(python))
    if os.path.realpath(actual['prefix']) != os.path.realpath(root):
        raise ValueError('selected interpreter no longer enters the declared venv')
    for field in ('python', 'implementation', 'abi', 'platform'):
        if field not in actual or actual[field] != manifest['base'].get(field):
            raise ValueError('Python environment '+field+' differs from its recorded base')
    return {'reference': reference, 'backend_id': definition['backend_id'], 'kind': 'python',
        'python': python, 'python_sha256': definition['python_sha256'], 'lock_sha256': definition['lock_sha256']}


def activate_environment(request, env, cwd, binding):
    if set(request.get('env', {})) & {'VIRTUAL_ENV','PYTHONHOME','PYTHONPATH','PYTHONUSERBASE','PYTHONNOUSERSITE'}:
        raise ValueError('request env overrides a variable owned by the selected Python environment')
    python = binding['python']; root = os.path.dirname(os.path.dirname(python))
    env['PATH'] = os.path.dirname(python) + os.pathsep + env.get('PATH', '')
    env.update(VIRTUAL_ENV=root, PYTHONNOUSERSITE='1', PYTHONDONTWRITEBYTECODE='1')
    command = list(request['command']); program = command[0]
    if program in ('python', 'python3'): resolved = python
    elif '/' in program: resolved = os.path.join(cwd, program)
    else:
        paths = [os.path.join(cwd, entry) for entry in env['PATH'].split(os.pathsep)]
        resolved = shutil.which(program, path=os.pathsep.join(paths))
        if not resolved: raise ValueError('program not found in the selected environment PATH')
    command[0] = resolved; binding['resolved_program'] = resolved
    return command
