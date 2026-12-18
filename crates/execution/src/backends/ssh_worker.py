"""Private POSIX execution adapter sent through an authenticated SSH channel.

The helper owns only process receipts. Parent connection loss never dispatches
again or claims cancellation. fcntl ownership prevents stale PID signalling.
"""
import base64, datetime, fcntl, hashlib, json, os, selectors, shutil, signal, subprocess, sys, time


def stamp():
    return datetime.datetime.now(datetime.timezone.utc).isoformat().replace('+00:00', 'Z')


def save(path, data):
    temp = path + '.tmp-' + str(os.getpid())
    with open(temp, 'w') as f:
        json.dump(data, f, separators=(',', ':')); f.flush(); os.fsync(f.fileno())
    os.replace(temp, path)


def load(path):
    with open(path) as f:
        return json.load(f)


def locked(path, blocking=True, shared=False):
    f = open(path, 'a+b')
    try:
        fcntl.flock(f, (fcntl.LOCK_SH if shared else fcntl.LOCK_EX) | (0 if blocking else fcntl.LOCK_NB))
    except BlockingIOError:
        f.close(); return None
    return f


def terminal(r):
    return r['status'] in ('completed', 'failed', 'cancelled', 'timed_out')


def observe(job):
    r = load(job + '/receipt.json')
    if not terminal(r):
        # Shared probes cannot mistake another observer for the exclusive owner.
        owner = locked(job + '/owner.lock', False, shared=True)
        if owner:
            r = load(job + '/receipt.json')
            if not terminal(r):
                r.update(status='unknown', error='remote supervisor is absent; process state requires reconciliation')
                save(job + '/receipt.json', r)
            owner.close()
    return r


def pause_admission(job, receipt):
    while os.path.exists(job+'/pause') and not os.path.exists(job+'/cancel'):
        if receipt['status'] != 'paused':
            receipt['status'] = 'paused'; save(job+'/receipt.json', receipt)
        time.sleep(.01)
    if receipt['status'] == 'paused':
        receipt['status'] = 'queued'; save(job+'/receipt.json', receipt)


class Suspension:
    def __init__(self):
        self.since = None
        self.elapsed = 0

    def update(self, job, receipt, pid, stopping, send):
        pause = not stopping and os.path.exists(job+'/pause')
        if pause == (self.since is not None): return
        send(signal.SIGSTOP if pause else signal.SIGCONT)
        if pause:
            if os.waitid(os.P_PID, pid, os.WSTOPPED|os.WNOHANG|os.WNOWAIT) is None: return
            self.since = time.monotonic(); receipt['status'] = 'paused'
        else:
            self.elapsed += time.monotonic()-self.since; self.since = None; receipt['status'] = 'running'
        save(job+'/receipt.json', receipt)

    def running_elapsed(self, started):
        return (self.since or time.monotonic())-started-self.elapsed


def work(cfg, request, job, receipt, owner):
    os.setsid()
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    if null > 2:
        os.close(null)
    slot = None
    process = None
    try:
        slots = cfg['state_root'] + '/capacity'
        os.makedirs(slots, mode=0o700, exist_ok=True)
        while slot is None:
            pause_admission(job, receipt)
            if os.path.exists(job + '/cancel'):
                receipt.update(status='cancelled', completed_at=stamp()); save(job+'/receipt.json', receipt); return
            for index in range(cfg['max_concurrent']):
                slot = locked(slots + '/' + str(index) + '.lock', False)
                if slot:
                    break
            if slot is None:
                time.sleep(.05)
        root = os.path.realpath(cfg['workspace_root'])
        cwd = os.path.realpath(os.path.join(root, request.get('cwd', '.')))
        if os.path.commonpath((root, cwd)) != root or not os.path.isdir(cwd):
            raise ValueError('remote cwd must be a directory inside the configured remote workspace')
        limits = request.get('limits', {})
        def apply_limits():
            import resource
            for key, code in [('address_space_bytes', resource.RLIMIT_AS), ('cpu_time_seconds', resource.RLIMIT_CPU)]:
                if key in limits:
                    value = int(limits[key]); resource.setrlimit(code, (value, value))
        env = {k:v for k,v in os.environ.items() if k in ('PATH','LANG','LC_ALL','TZ')}
        env['HOME'] = root; env.update(request.get('env', {}))
        command = request['command']
        if request.get('environment_ref'):
            binding = verify_environment(load(job+'/environment.json'), request['environment_ref'], root)
            command = activate_environment(request, env, cwd, binding)
            receipt['environment'] = binding; save(job+'/receipt.json', receipt)
        pause_admission(job, receipt)
        if os.path.exists(job + '/cancel'):
            receipt.update(status='cancelled', completed_at=stamp()); save(job+'/receipt.json', receipt); return
        # Registration precedes spawn. No later RPC retries this spawn, including
        # when the owner died between Popen and recording its actual identity.
        input_data = request.get('stdin')
        process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE if input_data is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True, preexec_fn=apply_limits)
        receipt.update(status='running', pid=process.pid, started_at=stamp())
        save(job+'/receipt.json', receipt)
        selector=selectors.DefaultSelector(); outputs={}; digests={}; counts={}; totals={}
        for name, pipe in [('stdout',process.stdout),('stderr',process.stderr)]:
            os.set_blocking(pipe.fileno(),False); selector.register(pipe, selectors.EVENT_READ, name)
            outputs[name]=open(job+'/'+name,'wb');digests[name]=hashlib.sha256();counts[name]=0;totals[name]=0
        pending = memoryview(input_data.encode('utf-8')) if input_data is not None else None
        if pending is not None:
            os.set_blocking(process.stdin.fileno(), False)
            if pending:
                selector.register(process.stdin, selectors.EVENT_WRITE, 'stdin')
            else:
                process.stdin.close()
        def close_input():
            if process.stdin is not None and not process.stdin.closed:
                try: selector.unregister(process.stdin)
                except KeyError: pass
                process.stdin.close()
        started=time.monotonic();stopping=None;sent_at=None;suspension=Suspension()
        cap=request.get('max_output_bytes')
        while True:
            for key,_ in selector.select(.02):
                if key.data == 'stdin':
                    try:
                        count = os.write(key.fileobj.fileno(), pending[:65536])
                        pending = pending[count:]
                        if not pending: close_input()
                    except BrokenPipeError: close_input()
                    except BlockingIOError: pass
                    continue
                data=os.read(key.fileobj.fileno(),65536);name=key.data
                if not data:
                    selector.unregister(key.fileobj);continue
                totals[name]+=len(data);part=data if cap is None else data[:max(0,cap-counts[name])]
                outputs[name].write(part);outputs[name].flush();digests[name].update(part);counts[name]+=len(part)
            exited=os.waitid(os.P_PID,process.pid,os.WEXITED|os.WNOHANG|os.WNOWAIT)
            if exited is not None:
                # Keep the unreaped leader identity until all descendants end.
                try: os.killpg(process.pid,signal.SIGKILL)
                except ProcessLookupError: pass
                code=process.wait()
                close_input()
                # Pipe tails were written before waitid; drain them without an
                # unbounded read or depending on descendants keeping fds open.
                for key in list(selector.get_map().values()):
                    while True:
                        try: data=os.read(key.fileobj.fileno(),65536)
                        except BlockingIOError: break
                        if not data: break
                        name=key.data;totals[name]+=len(data);part=data if cap is None else data[:max(0,cap-counts[name])]
                        outputs[name].write(part);digests[name].update(part);counts[name]+=len(part)
                break
            suspension.update(job, receipt, process.pid, stopping or os.path.exists(job+'/cancel'), lambda sig: os.killpg(process.pid, sig))
            if stopping is None:
                if os.path.exists(job+'/cancel'): stopping='cancelled'
                elif request.get('timeout_ms') is not None and suspension.running_elapsed(started)*1000>=request['timeout_ms']: stopping='timed_out'
                if stopping:
                    close_input()
                    os.killpg(process.pid,signal.SIGTERM);sent_at=time.monotonic()
            elif time.monotonic()-sent_at>=.2:
                os.killpg(process.pid,signal.SIGKILL)
        for name,f in outputs.items():
            f.flush();os.fsync(f.fileno());f.close()
            receipt[name+'_truncated']=totals[name]>counts[name]
            receipt[name]={'asset_id':'execution:'+request['execution_id']+':'+name,'uri':'execution://'+request['execution_id']+'/'+name,'media_type':'application/octet-stream','sha256':digests[name].hexdigest(),'size_bytes':counts[name]}
        receipt.update(status=stopping or ('completed' if code==0 else 'failed'),exit_code=code,completed_at=stamp())
        if code != 0: receipt['error']='remote process exited with code '+str(code)
        save(job+'/receipt.json',receipt)
    except BaseException as error:
        if process is not None and process.returncode is None:
            try: os.killpg(process.pid,signal.SIGKILL)
            except ProcessLookupError: pass
            process.wait()
        receipt.update(status='failed',error=str(error),completed_at=stamp());save(job+'/receipt.json',receipt)
    finally:
        if slot: slot.close()
        owner.close()


def main(payload):
    if not hasattr(os,'waitid') or not hasattr(os,'fork'):
        raise ValueError('SSH execution requires a POSIX Python with fork and waitid/WNOWAIT')
    cfg=payload['config'];op=payload['op']
    if op.startswith('file_upload_'):
        return remote_upload_operation(cfg['workspace_root'], cfg['state_root'], payload)
    if op.startswith('file_'):
        return remote_file_operation(cfg['workspace_root'], payload)
    if op=='environment_probe':
        return verify_environment(payload['environment'], payload['reference'], cfg['workspace_root'])
    if op=='probe':
        if not os.path.isdir(cfg['workspace_root']): raise ValueError('remote workspace does not exist')
        return remote_resources()
    root=os.path.realpath(cfg['workspace_root']);state=os.path.realpath(os.path.expanduser(cfg['state_root']))
    cfg['state_root']=state
    if os.path.commonpath((root,state)) == root: raise ValueError('remote execution state must be outside remote workspace')
    os.makedirs(state,mode=0o700,exist_ok=True)
    binding_lock=locked(state+'/binding.lock')
    binding_path=state+'/workspace.json'
    if os.path.exists(binding_path):
        if load(binding_path).get('workspace_root') != root: raise ValueError('remote state belongs to another workspace')
    else: save(binding_path, {'workspace_root':root})
    binding_lock.close()
    ident=payload['native_id']
    if not ident or any(c not in 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_' for c in ident): raise ValueError('invalid remote execution identity')
    job=state+'/'+ident
    if op=='purge':
        dispatch=locked(state+'/dispatch.lock')
        if not os.path.exists(job): return True
        request=load(job+'/request.json')
        if request.get('run_id') != payload.get('run_id'): raise ValueError('remote execution owner differs')
        owner=locked(job+'/owner.lock',False)
        if not owner: return False
        if not terminal(load(job+'/receipt.json')): return False
        shutil.rmtree(job)
        return True
    if op in ('start', 'terminal_start'):
        dispatch=locked(state+'/dispatch.lock');os.makedirs(job,mode=0o700,exist_ok=True)
        request=payload['request'];path=job+'/request.json'
        mode = {'mode':'terminal','size':payload['size']} if op=='terminal_start' else {'mode':'pipes'}
        if os.path.exists(path):
            if load(path)!=request: raise ValueError('remote execution identity has a different request')
            existing_mode = load(job+'/io.json') if os.path.exists(job+'/io.json') else {'mode':'pipes'}
            if existing_mode != mode: raise ValueError('remote execution identity has a different terminal request')
            dispatch.close();return observe(job)
        owner=locked(job+'/owner.lock')
        if request.get('environment_ref'):
            if not payload.get('environment'): raise ValueError('selected environment definition is absent')
            save(job+'/environment.json',payload['environment'])
        save(path,request)
        save(job+'/io.json', mode)
        if op=='terminal_start':
            for name in ('terminal-output','terminal-commands','terminal-queue'):
                os.makedirs(job+'/'+name, mode=0o700, exist_ok=True)
            stream = request.get('max_output_bytes') is None
            if stream:
                with open(job+'/stdout', 'wb') as output: output.flush(); os.fsync(output.fileno())
            save(job+'/terminal-output/index.json', {'oldest':0,'end':0,'storage':'stream' if stream else 'segments'})
            save(job+'/terminal-meta.json', {'size':payload['size'],'input_cursor':0,'command_cursor':0})
        receipt=payload['receipt'];receipt['backend_execution_id']=ident;receipt['workspace_root']=root;save(job+'/receipt.json',receipt)
        pid=os.fork()
        if pid==0:
            dispatch.close()
            (tty_work if op=='terminal_start' else work)(cfg,request,job,receipt,owner)
            os._exit(0)
        owner.close();dispatch.close();return receipt
    if not os.path.isfile(job+'/request.json'): raise ValueError('remote execution registration is not present; no implicit redispatch')
    if op.startswith('terminal_'):
        if load(job+'/io.json')['mode'] != 'terminal': raise ValueError('execution does not own an interactive terminal')
        if op=='terminal_attach': return tty_attach(job, payload)
        if op in ('terminal_input','terminal_resize'): return tty_command(job, payload)
    if op=='receipt': return observe(job)
    if op=='cancel':
        r=observe(job)
        if not terminal(r) and r['status']!='unknown':
            with open(job+'/cancel','ab') as f: f.flush();os.fsync(f.fileno())
        return observe(job)
    if op in ('pause', 'resume'):
        r=observe(job)
        if not terminal(r) and r['status']!='unknown':
            if op=='pause':
                with open(job+'/pause','ab') as f: f.flush();os.fsync(f.fileno())
            else:
                try: os.unlink(job+'/pause')
                except FileNotFoundError: pass
        return observe(job)
    if op=='output':
        stream=payload['stream']
        if stream not in ('stdout','stderr'): raise ValueError('invalid stream')
        offset=payload['offset'];limit=min(payload['max_bytes'],1048576)
        try:
            with open(job+'/'+stream,'rb') as f:
                size=os.fstat(f.fileno()).st_size;f.seek(offset);data=f.read(min(limit,max(0,size-offset)))
        except FileNotFoundError:
            receipt=load(job+'/receipt.json')
            if receipt.get(stream) is not None:
                raise FileNotFoundError('retained '+stream+' output is missing for execution '+receipt['execution_id'])
            size=0;data=b''
        return {'data':list(data),'offset':offset,'next_offset':offset+len(data),'total_bytes':size,'truncated':offset+len(data)<size}
    raise ValueError('unknown SSH execution operation')

try:
    print(json.dumps({'ok':main(control_payload)},separators=(',',':')))
except Exception as error:
    print(json.dumps({'error':str(error)},separators=(',',':')))
    sys.exit(1)
