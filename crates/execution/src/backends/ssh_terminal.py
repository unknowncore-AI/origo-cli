"""Native remote PTY owned independently of each SSH control connection.

The private command queue is consumed only by the original owner. A pending
write is never replayed; completed input IDs retain their byte acknowledgement.
"""
import errno, struct, termios, threading, uuid


def tty_size(fd, size):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', size['rows'], size['cols'],
                size.get('pixel_width', 0), size.get('pixel_height', 0)))


def tty_log_append(job, data, cap):
    directory = job + '/terminal-output'
    with locked(directory + '/output.lock'):
        index = load(directory + '/index.json')
        previous_oldest = index['oldest']
        end = index['end'] + len(data)
        oldest = 0 if cap is None else max(0, end - cap)
        stream = index.get('storage', 'segments') == 'stream'
        if stream:
            with open(job+'/stdout', 'r+b') as f:
                f.seek(index['end']); f.write(data); f.flush(); os.fsync(f.fileno())
        else:
            cursor = max(index['end'], oldest)
            while cursor < end:
                segment, offset = divmod(cursor, 65536)
                count = min(65536 - offset, end - cursor)
                path = directory + '/' + str(segment).zfill(20) + '.bin'
                with open(path, 'r+b' if os.path.exists(path) else 'w+b') as f:
                    f.seek(offset); f.write(data[cursor-index['end']:cursor-index['end']+count])
                    f.flush(); os.fsync(f.fileno())
                cursor += count
        index.update(oldest=oldest, end=end)
        save(directory + '/index.json', index)
        if not stream:
            for segment in range(previous_oldest//65536, oldest//65536):
                try: os.unlink(directory + '/' + str(segment).zfill(20) + '.bin')
                except FileNotFoundError: pass



def tty_log_read(job, requested, limit):
    directory = job + '/terminal-output'
    if not os.path.exists(directory + '/index.json'):
        if requested: raise ValueError('terminal cursor is beyond committed output')
        return dict(data=[], cursor=0, next_cursor=0, oldest_cursor=0, end_cursor=0, gap=False, eof=False)
    with locked(directory + '/output.lock'):
        index = load(directory + '/index.json')
        if requested < 0 or requested > index['end']:
            raise ValueError('terminal cursor is beyond committed output')
        start = cursor = max(requested, index['oldest'])
        end = min(index['end'], start + min(limit, 1048576))
        data = bytearray()
        if index.get('storage', 'segments') == 'stream':
            with open(job+'/stdout', 'rb') as f:
                f.seek(start); data.extend(f.read(end-start))
            if len(data) != end-start: raise ValueError('terminal output stream is incomplete')
            cursor = end
        else:
            while cursor < end:
                segment, offset = divmod(cursor, 65536)
                count = min(65536-offset, end-cursor)
                with open(directory + '/' + str(segment).zfill(20) + '.bin', 'rb') as f:
                    f.seek(offset); part = f.read(count)
                if len(part) != count: raise ValueError('terminal output segment is incomplete')
                data.extend(part); cursor += count
        return dict(data=list(data), cursor=start, next_cursor=cursor,
                    oldest_cursor=index['oldest'], end_cursor=index['end'],
                    gap=requested < index['oldest'], eof=False)


def tty_attach(job, payload):
    r = observe(job)
    meta = load(job + '/terminal-meta.json')
    output = tty_log_read(job, payload['cursor'], payload['max_bytes'])
    output['eof'] = terminal(r) and output['next_cursor'] == output['end_cursor']
    return dict(receipt=r, size=meta['size'], input_cursor=meta['input_cursor'],
                output=output, writable=r['status'] == 'running' and not os.path.exists(job+'/cancel'))


def tty_command(job, payload):
    is_input = payload['op'] == 'terminal_input'
    value = payload['input'] if is_input else payload['size']
    ident = value['input_id'] if is_input else uuid.uuid4().hex
    if not ident or len(ident) > 128 or any(c not in 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_' for c in ident):
        raise ValueError('invalid terminal input identity')
    if is_input:
        data = bytes(value['data'])
        if len(data) > 65536: raise ValueError('terminal input exceeds 65536 bytes')
        digest = hashlib.sha256(data).hexdigest()
    else:
        if not 1 <= value['rows'] <= 32767 or not 1 <= value['cols'] <= 32767:
            raise ValueError('invalid terminal dimensions')
        digest = None
    kind = 'input' if is_input else 'resize'
    record_path = job + '/terminal-commands/' + kind + '-' + ident + '.json'
    with locked(job + '/terminal.lock'):
        existing = os.path.exists(record_path)
        if existing:
            record = load(record_path)
            if record['sha256'] != digest: raise ValueError('input ID already has different content')
        else:
            record = dict(kind=kind, id=ident, sha256=digest, state='queued', result=None)
        if record['state'] == 'queued':
            if observe(job)['status'] != 'running' or os.path.exists(job+'/cancel'):
                raise ValueError('terminal input is closed or its owner is absent')
            meta = load(job + '/terminal-meta.json')
            sequence = record.get('sequence')
            if sequence is None and existing:
                # Retain the position of records created before sequence was
                # persisted with the acknowledgement ledger.
                for name in os.listdir(job + '/terminal-queue'):
                    if name.endswith('.json') and load(job+'/terminal-queue/'+name)['record'] == kind+'-'+ident+'.json':
                        sequence = int(name[:-5]); break
            if sequence is None:
                sequence = meta.get('command_cursor', 0) + 1
                meta['command_cursor'] = sequence; save(job + '/terminal-meta.json', meta)
            record['sequence'] = sequence; save(record_path, record)
            queued = job + '/terminal-queue/' + str(sequence).zfill(20) + '.json'
            # Retrying the same input ID completes interrupted publication;
            # pending commands have crossed the write boundary and never replay.
            if not os.path.exists(queued):
                save(queued, dict(record=kind+'-'+ident+'.json', value=value))
    deadline = time.monotonic() + 5
    while True:
        record = load(record_path)
        if record['state'] == 'complete':
            if not is_input:
                os.unlink(record_path)
                if record.get('error'): raise ValueError(record['error'])
            return record['result']
        if time.monotonic() >= deadline or observe(job)['status'] not in ('running', 'queued'):
            raise ValueError('terminal command has no confirmed acknowledgement; retain input_id, never resend as a new input')
        time.sleep(.01)


def tty_commands(job, master, stopped):
    names = sorted(name for name in os.listdir(job+'/terminal-queue') if name.endswith('.json'))[:16]
    for name in names:
        with locked(job + '/terminal.lock'):
            path = job + '/terminal-queue/' + name
            command = load(path); value = command['value']
            record_path = job + '/terminal-commands/' + command['record']
            record = load(record_path)
            # Persist the uncertain boundary and delete raw input before writing.
            # Only this owner can write; no recovery path consumes pending again.
            record['state'] = 'pending'; save(record_path, record); os.unlink(path)
        # Input backpressure must not hold the metadata lock or stop the output
        # and lifecycle observer. A live owner continues this same Pending write;
        # no reconnection or replacement owner replays it.
        error = 'terminal input is closed' if stopped.is_set() else None
        accepted = 0
        if record['kind'] == 'input':
            data = bytes(value['data'])
            while not error and accepted < len(data):
                if stopped.is_set():
                    error = 'terminal input is closed'; break
                try:
                    count = os.write(master, data[accepted:])
                    if count == 0: error = 'terminal input is closed'
                    accepted += count
                except BlockingIOError: stopped.wait(.005)
                except InterruptedError: pass
                except OSError as cause: error = str(cause)
        elif not error:
            try: tty_size(master, value)
            except OSError as cause: error = str(cause)
        with locked(job + '/terminal.lock'):
            meta = load(job + '/terminal-meta.json')
            if record['kind'] == 'input':
                meta['input_cursor'] += accepted
                result = dict(input_id=record['id'], accepted_bytes=accepted,
                              input_cursor=meta['input_cursor'], error=error)
            else:
                if not error: meta['size'] = value
                result = meta['size']
            save(job + '/terminal-meta.json', meta)
            record.update(state='complete', result=result, error=error); save(record_path, record)
    return bool(names)


def tty_signal(master, pid, sig):
    try:
        foreground = os.tcgetpgrp(master)
        if foreground > 0 and foreground != pid and os.getsid(foreground) == pid:
            os.killpg(foreground, sig)
    except ProcessLookupError: pass
    except OSError as error:
        if error.errno not in (errno.EIO, errno.ENOTTY): raise
    try: os.killpg(pid, sig)
    except ProcessLookupError: pass


def tty_work(cfg, request, job, receipt, owner):
    os.setsid()
    save(job+'/terminal-owner.json', {'pid':os.getpid(), 'started_at':stamp()})
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2): os.dup2(null, fd)
    if null > 2: os.close(null)
    process = slot = master = commands = None
    input_stop = threading.Event()
    input_errors = []
    try:
        # Default interactive shells do not occupy a batch slot while waiting
        # for input. Explicit resource/native limit requests retain admission.
        admitted = request.get('resources') is not None or any(
            value is not None for value in request.get('limits', {}).values())
        slots = cfg['state_root'] + '/capacity'
        if admitted: os.makedirs(slots, mode=0o700, exist_ok=True)
        while admitted and slot is None:
            pause_admission(job, receipt)
            if os.path.exists(job+'/cancel'):
                receipt.update(status='cancelled', completed_at=stamp()); save(job+'/receipt.json', receipt); return
            for index in range(cfg['max_concurrent']):
                slot = locked(slots+'/'+str(index)+'.lock', False)
                if slot: break
            if slot is None: time.sleep(.05)
        root = os.path.realpath(cfg['workspace_root'])
        cwd = os.path.realpath(os.path.join(root, request.get('cwd', '.')))
        if os.path.commonpath((root, cwd)) != root or not os.path.isdir(cwd):
            raise ValueError('remote cwd must remain inside the configured remote workspace')
        env = {k:v for k,v in os.environ.items() if k in ('PATH','LANG','LC_ALL','TZ')}
        env.update(HOME=root, TERM='xterm-256color'); env.update(request.get('env', {}))
        command = request['command']
        if request.get('environment_ref'):
            binding = verify_environment(load(job+'/environment.json'), request['environment_ref'], root)
            command = activate_environment(request, env, cwd, binding)
            receipt['environment'] = binding; save(job+'/receipt.json', receipt)
        # Interactive terminals may bypass batch capacity, but never control.
        pause_admission(job, receipt)
        if os.path.exists(job+'/cancel'):
            receipt.update(status='cancelled', completed_at=stamp()); save(job+'/receipt.json', receipt); return
        master, slave = os.openpty(); tty_size(slave, load(job+'/terminal-meta.json')['size'])
        def prepare_child():
            import resource
            os.setsid(); fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
            for key, code in [('address_space_bytes', resource.RLIMIT_AS), ('cpu_time_seconds', resource.RLIMIT_CPU)]:
                value = request.get('limits', {}).get(key)
                if value is not None: resource.setrlimit(code, (int(value), int(value)))
        try:
            process = subprocess.Popen(command, cwd=cwd, env=env, stdin=slave, stdout=slave,
                                       stderr=slave, preexec_fn=prepare_child)
        finally: os.close(slave)
        os.set_blocking(master, False)
        receipt.update(status='running', pid=process.pid, started_at=stamp()); save(job+'/receipt.json', receipt)
        def consume_commands():
            try:
                while True:
                    worked = tty_commands(job, master, input_stop)
                    if input_stop.is_set() and not worked: return
                    if not worked: input_stop.wait(.01)
            except BaseException as error: input_errors.append(error)
        commands = threading.Thread(target=consume_commands, name='terminal-input')
        commands.start()
        started = time.monotonic(); stopping = sent_at = None; eof = False; suspension = Suspension()
        cap = request.get('max_output_bytes')
        def drain():
            nonlocal eof
            pending = bytearray()
            for _ in range(16):
                try: data = os.read(master, 65536)
                except BlockingIOError: break
                except OSError as error:
                    if error.errno == errno.EIO: eof = True; break
                    if pending: tty_log_append(job, pending, cap)
                    raise
                if not data: eof = True; break
                pending.extend(data)
            if pending: tty_log_append(job, pending, cap)
            return bool(pending)
        while True:
            if input_errors: raise input_errors[0]
            progress = drain()
            exited = os.waitid(os.P_PID, process.pid, os.WEXITED|os.WNOHANG|os.WNOWAIT)
            if exited is not None:
                tty_signal(master, process.pid, signal.SIGKILL); code = process.wait(); drain(); break
            suspension.update(job, receipt, process.pid, stopping or os.path.exists(job+'/cancel'), lambda sig: tty_signal(master, process.pid, sig))
            if stopping is None:
                if os.path.exists(job+'/cancel'): stopping = 'cancelled'
                elif request.get('timeout_ms') is not None and suspension.running_elapsed(started)*1000 >= request['timeout_ms']:
                    stopping = 'timed_out'
                if stopping:
                    input_stop.set()
                    tty_signal(master, process.pid, signal.SIGTERM); sent_at = time.monotonic()
            elif time.monotonic()-sent_at >= .2: tty_signal(master, process.pid, signal.SIGKILL)
            if not progress: time.sleep(.01)
        input_stop.set(); commands.join()
        if input_errors: raise input_errors[0]
        # A default complete log is already its final artifact. Older segmented
        # logs and explicitly retained suffixes are materialized once on exit.
        digest = hashlib.sha256(); size = 0; cursor = 0; truncated = not eof
        index = load(job+'/terminal-output/index.json')
        if index.get('storage', 'segments') == 'stream':
            with open(job+'/stdout', 'rb') as f:
                while data := f.read(1048576): digest.update(data); size += len(data)
        else:
            with open(job+'/stdout', 'wb') as f:
                while True:
                    page = tty_log_read(job, cursor, 1048576); data = bytes(page['data'])
                    f.write(data); digest.update(data); size += len(data); truncated |= page['gap']
                    cursor = page['next_cursor']
                    if cursor == page['end_cursor']: break
                f.flush(); os.fsync(f.fileno())
        receipt['stdout'] = dict(asset_id='execution:'+request['execution_id']+':stdout',
            uri='execution://'+request['execution_id']+'/stdout', media_type='application/octet-stream',
            sha256=digest.hexdigest(), size_bytes=size)
        receipt.update(stderr=None, stdout_truncated=truncated, stderr_truncated=False,
                       status=stopping or ('completed' if code == 0 else 'failed'),
                       exit_code=code, completed_at=stamp())
        if code != 0: receipt['error'] = 'remote PTY exited with code '+str(code)
        save(job+'/receipt.json', receipt)
    except BaseException as error:
        if process is not None and process.returncode is None:
            try: tty_signal(master, process.pid, signal.SIGKILL)
            except OSError: pass
            process.wait()
        receipt.update(status='failed', error=str(error), completed_at=stamp()); save(job+'/receipt.json', receipt)
    finally:
        input_stop.set()
        if commands is not None: commands.join()
        # Commands accepted just before exit receive explicit zero-byte closure.
        while any(name.endswith('.json') for name in os.listdir(job+'/terminal-queue')):
            tty_commands(job, master, input_stop)
        if master is not None: os.close(master)
        if slot: slot.close()
        owner.close()
