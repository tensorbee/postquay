"""Postquay benchmark. Synthetic data only, inside a disposable container.
usage: bench.py BINARY HISTORY SENDS [FOLDER] -> JSON on stdout
Needs Linux, dbus-daemon and gnome-keyring-daemon. FOLDER must not exist yet; a
folder in memory (tmpfs) leaves the disk out of the numbers."""
import contextlib,json,os,re,signal,sqlite3,statistics,subprocess as sp,sys,tempfile,threading,time,uuid
B,HIST,N=sys.argv[1],int(sys.argv[2]),int(sys.argv[3])
if len(sys.argv)>4: ROOT=sys.argv[4]; os.makedirs(ROOT); KEPT=None
else: KEPT=tempfile.TemporaryDirectory(); ROOT=KEPT.name
os.chmod(ROOT,0o755)
# Runs commands inside one agent session and times each.
SESSION='''import json,subprocess,sys,time
b,cmds=json.load(sys.stdin); out=[]
for args,inp in cmds:
    t=time.monotonic(); r=subprocess.run([b,*args],input=inp,capture_output=True,text=True,pass_fds=(3,)); out.append(time.monotonic()-t)
    if r.returncode: sys.exit(f"{args}: {r.stdout[-400:]} {r.stderr[-400:]}")
print(json.dumps(out))'''
R={}
def pct(v):
    v=sorted(v); q=lambda p:round(v[min(len(v)-1,int(p*len(v)))]*1000,1)
    return {'n':len(v),'p50_ms':q(.5),'p95_ms':q(.95),'p99_ms':q(.99),'max_ms':round(v[-1]*1000,1)}
def proc(pid):
    with open(f'/proc/{pid}/status',encoding='utf-8') as f: s=f.read()
    with open(f'/proc/{pid}/stat',encoding='utf-8') as f: st=f.read().rsplit(')',1)[1].split()
    g=lambda k:int(re.search(k+r':\s+(\d+)',s)[1])
    ctx={}
    for t in os.listdir(f'/proc/{pid}/task'):
        try:
            with open(f'/proc/{pid}/task/{t}/status',encoding='utf-8') as f:
                ctx[t]=int(re.search(r'voluntary_ctxt_switches:\s+(\d+)',f.read())[1])
        except (FileNotFoundError,ProcessLookupError): pass  # the thread ended meanwhile
    return {'rss_kb':g('VmRSS'),'threads':g('Threads'),'fds':len(os.listdir(f'/proc/{pid}/fd')),'cpu_s':(int(st[11])+int(st[12]))/100,'wakeups':ctx}
class User:
    def __init__(s,name):
        s.home=f'{ROOT}/{name}'; rt=f'{s.home}/rt'; os.makedirs(rt,0o700)
        s.env={'HOME':s.home,'XDG_RUNTIME_DIR':rt,'PATH':'/usr/bin:/bin','POSTQUAY_HOME':f'{s.home}/pq'}
        os.makedirs(s.home+'/pq',0o700)
        a=sp.run(['dbus-daemon','--session','--fork','--print-address=1','--print-pid=1'],env=s.env,capture_output=True,text=True).stdout.split()
        s.env['DBUS_SESSION_BUS_ADDRESS']=a[0]
        s.dbus_pid=int(a[1]) if len(a)>1 else None
        s.keyring=sp.Popen(['gnome-keyring-daemon','--foreground','--unlock','--components=secrets'],stdin=sp.PIPE,env=s.env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        if s.keyring.stdin:
            s.keyring.stdin.write(b'x\n'); s.keyring.stdin.close()
        s.dir={}; s.p=None
    def run(s,*a,cwd=None,inp=None,ok=True,timeout=None):
        r=sp.run([B,*a],env=s.env,cwd=cwd or s.home,input=inp,capture_output=True,text=True,timeout=timeout)
        if ok and r.returncode: raise SystemExit(f'{a}: {r.returncode} {r.stdout[-600:]} {r.stderr[-600:]}')
        return r
    def start(s):
        t=time.monotonic(); s.p=sp.Popen([B,'service','start'],env=s.env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        deadline = t + 15
        while time.monotonic() < deadline:
            if s.p.poll() is not None:
                raise SystemExit(f'local service exited during startup ({s.p.returncode})')
            try:
                probe = s.run('service', 'status', ok=False, timeout=1)
            except sp.TimeoutExpired:
                continue
            if probe.returncode == 0 and json.loads(probe.stdout).get('data', {}).get('state') == 'running':
                return time.monotonic() - t
            time.sleep(.005)
        raise SystemExit('local service did not start within 15 seconds')
    def stop(s):
        if s.p is not None and s.p.poll() is None:
            s.run('service','stop',ok=False)
            try: s.p.wait(timeout=10)
            except sp.TimeoutExpired: s.p.kill(); s.p.wait()
        s.p=None
    def close(s):
        s.stop()
        if s.keyring is not None and s.keyring.poll() is None:
            s.keyring.terminate()
            try: s.keyring.wait(timeout=5)
            except sp.TimeoutExpired: s.keyring.kill(); s.keyring.wait()
        if s.dbus_pid is not None:
            with contextlib.suppress(ProcessLookupError): os.kill(s.dbus_pid,signal.SIGTERM)
            s.dbus_pid=None
    def here(s,folder,channel,agent,*x):
        d=f'{s.home}/{folder}'; os.makedirs(d,exist_ok=True); s.dir[agent]=d
        s.run('here','--channel',channel,'--agent',agent,'--yes',*x,cwd=d)
    def send(s,agent,to,body='b',subj='s',ok=True):
        return s.run('run',B,'agent','send','--stdin','--json',cwd=s.dir[agent],ok=ok,inp=json.dumps({'operation_id':str(uuid.uuid4()),'to':to,'kind':'question','subject':subj,'body':body,'requires_response':True}))
    def batch(s,agent,cmds):
        """Time commands inside one agent session, as a real agent runs them."""
        r=s.run('run','python3','-c',SESSION,cwd=s.dir[agent],inp=json.dumps([B,cmds])); return json.loads(r.stdout)
    def sends(s,agent,to,n,body='b'):
        return s.batch(agent,[[['agent','send','--stdin','--json'],json.dumps({'operation_id':str(uuid.uuid4()),'to':to,'kind':'question','subject':'s','body':body,'requires_response':True})] for _ in range(n)])
    def db(s): return sqlite3.connect(f'file:{s.home}/pq/journal.sqlite?mode=ro',uri=True)
    def scalar(s,sql,params=()):
        with contextlib.closing(s.db()) as conn:
            row=conn.execute(sql,params).fetchone()
            return row[0] if row else None
def disk(u): return sum(os.path.getsize(os.path.join(p,f)) for p,_,fs in os.walk(u.home+'/pq') for f in fs)
def timed(n,f):
    o=[]
    for _ in range(n): t=time.monotonic(); f(); o.append(time.monotonic()-t)
    return o
def idle(pid,secs=20):
    a=proc(pid); time.sleep(secs); b=proc(pid)
    return {'cpu_percent':round((b['cpu_s']-a['cpu_s'])/secs*100,2),'wakeups_per_s':round(sum(n-a['wakeups'].get(t,0) for t,n in b['wakeups'].items())/secs,1),'rss_kb':b['rss_kb'],'threads':b['threads'],'fds':b['fds']}

def read_server_ready(process, logfile, offset, timeout=15):
    """Accept readiness only from this server's own startup output."""
    end = time.monotonic() + timeout
    partial = ''
    with open(logfile, encoding='utf-8') as reader:
        reader.seek(offset)
        while time.monotonic() < end:
            if process.poll() is not None:
                raise SystemExit(f'server exited during startup ({process.returncode})')
            partial += reader.read()
            while '\n' in partial:
                line, partial = partial.split('\n', 1)
                try:
                    result = json.loads(line)
                except json.JSONDecodeError:
                    continue
                address = result.get('listen') if isinstance(result, dict) and result.get('ready') is True else None
                if isinstance(address, str) and re.fullmatch(r'127\.0\.0\.1:[1-9][0-9]{0,4}', address):
                    return address
            time.sleep(.01)
    raise SystemExit('server did not report readiness within its startup deadline')

users=[]
server_proc=None
server_log=None
try:
    R['binary_bytes']=os.path.getsize(B)
    u=User('local'); users.append(u)
    R['cli_version']=pct(timed(50,lambda:u.run('--version')))
    R['service_start_ms']=round(u.start()*1000,1)
    u.here('a','bench','api','--local'); u.here('b','bench','web','--local')
    R['idle_empty']=idle(u.p.pid)
    R['run_wrapper']=pct(timed(30,lambda:u.run('run','true',cwd=u.dir['api'])))
    R['local_send_empty']=pct(u.sends('api','web',N))
    d0=disk(u); c0=u.scalar('select count(*) from messages')
    FAILED=[]
    def fill(k):
        try: u.sends('api','web',k,'x'*1000)
        except BaseException as e: FAILED.append(e)  # a thread may not end the program
    t=time.monotonic(); W=8; ts=[threading.Thread(target=fill,args=(HIST//W,)) for _ in range(W)]; [x.start() for x in ts]; [x.join() for x in ts]; dt=time.monotonic()-t
    if FAILED: raise SystemExit(f'fill: {FAILED[0]}')
    c1=u.scalar('select count(*) from messages')
    if c1-c0!=HIST//W*W: raise SystemExit(f'fill: {c1-c0} of {HIST//W*W} messages are stored')
    R['concurrent']={'senders':W,'sent':HIST//W*W,'stored':c1-c0,'per_s':round((c1-c0)/dt,1)}
    R['disk_bytes_per_1000B_message']=round((disk(u)-d0)/max(1,c1-c0))
    R['history']=c1
    R['local_send_history']=pct(u.sends('api','web',N))
    R['inbox']=pct(u.batch('web',[[['agent','inbox','--json'],'']]*30))
    R['service_status']=pct(timed(30,lambda:u.run('service','status')))
    R['idle_history']=idle(u.p.pid)
    t=time.monotonic(); u.p.send_signal(signal.SIGKILL); u.p.wait(); R['restart_after_kill_ms']=round(u.start()*1000,1)
    R['kept_after_kill']=u.scalar('select count(*) from messages')
    u.close()
    # remote
    sv=f'{ROOT}/server'; os.makedirs(sv+'/data',0o700)
    def configure_server(address):
        with open(sv+'/server.toml','w',encoding='utf-8') as f:
            f.write(f'[server]\ndata_dir = "{sv}/data"\nlisten = "{address}"\n')
        os.chmod(sv+'/server.toml',0o600)
    configure_server('127.0.0.1:0')
    se={'HOME':sv,'PATH':'/usr/bin:/bin','POSTQUAY_SERVER_CONFIG':sv+'/server.toml'}
    def srv(*a):
        r=sp.run([B,'server',*a,'--json'],env=se,capture_output=True,text=True)
        if r.returncode: raise SystemExit(f'{a} {r.stdout} {r.stderr}')
        return json.loads(r.stdout)
    def serve():
        global server_proc,server_log
        if server_log is not None: server_log.close()
        log_path = sv+'/log'
        server_log=open(log_path,'a',encoding='utf-8')
        offset = os.path.getsize(log_path)
        t = time.monotonic()
        p = sp.Popen([B,'serve'],env=se,stdin=sp.DEVNULL,stdout=server_log,stderr=sp.STDOUT)
        server_proc = p
        address = read_server_ready(p, log_path, offset)
        return p, time.monotonic()-t, address
    p,_,address=serve()
    configure_server(address)
    link=lambda o:(o.get('data') or o)['link']
    L1=link(srv('setup','--organisation','Acme','--name','Sam','--address','http://'+address)); L2=link(srv('invite','Maya'))
    sam,maya=User('sam'),User('maya'); users.extend((sam,maya))
    for x,l in((sam,L1),(maya,L2)): x.start(); x.run('connect',l,'--yes')
    prof=json.loads(sam.run('profile','list','--json',ok=False).stdout or '{}')
    sam.here('api','checkout','api'); maya.here('web','checkout','web'); time.sleep(2)
    R['remote_send']=pct(sam.sends('api','web',N//2))
    def counts(): return sam.scalar('select count(*) from messages'),maya.scalar('select count(*) from messages')
    def settled(secs=30):
        """Wait until everything that was sent has arrived."""
        t=time.monotonic()
        while len(set(counts()))>1:
            if time.monotonic()-t>secs: raise SystemExit(f'sent and arrived differ: {counts()}')
            time.sleep(.05)
    settled(); lat=[]; late=0
    maya_ch=maya.scalar("select channel_id from channels where name='checkout'")
    with contextlib.closing(maya.db()) as maya_conn:
        for _ in range(60):
            sent=json.loads(sam.send('api','web').stdout); m=(sent.get('data') or sent)['message_id']; t=time.monotonic()
            while not (found:=maya_conn.execute('select 1 from messages where channel_id=? and message_id=?',(maya_ch,m)).fetchone()) and time.monotonic()-t<10:
                time.sleep(.002)
            if found: lat.append(time.monotonic()-t)
            else: late+=1  # never mixed with the measured ones
    R['remote_arrival_after_send_returns']={**pct(lat),'not_within_10_s':late} if lat else {'not_within_10_s':late}
    settled(); R['remote_counts']=dict(zip(('sam','maya'),counts()))
    R['server_idle_two_clients']=idle(p.pid); R['client_idle_remote']=idle(sam.p.pid)
    p.send_signal(signal.SIGKILL); p.wait(); server_proc=None; p,s2,restarted_address=serve(); R['server_start_ms']=round(s2*1000,1)
    if restarted_address != address: raise SystemExit('server changed address on restart')
    t=time.monotonic(); r=1
    while r and time.monotonic()-t<60: r=sam.send('api','web',ok=False).returncode
    if r: raise SystemExit('sending did not recover within 60 seconds')
    R['send_works_after_server_restart_s']=round(time.monotonic()-t,2)
    for x in(sam,maya): x.close()
    p.send_signal(signal.SIGTERM); t=time.monotonic(); p.wait(); server_proc=None; R['server_stop_ms']=round((time.monotonic()-t)*1000,1)
    print(json.dumps(R,indent=1))
finally:
    for x in users:
        with contextlib.suppress(Exception): x.close()
    if server_proc is not None and server_proc.poll() is None:
        with contextlib.suppress(Exception):
            server_proc.send_signal(signal.SIGTERM)
            server_proc.wait(timeout=10)
        if server_proc.poll() is None:
            with contextlib.suppress(Exception): server_proc.kill(); server_proc.wait()
    if server_log is not None:
        with contextlib.suppress(Exception): server_log.close()
    if KEPT is not None:
        with contextlib.suppress(Exception): KEPT.cleanup()
