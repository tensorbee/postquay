"""Postquay benchmark. Synthetic data only, inside a disposable container.
usage: bench.py BINARY HISTORY SENDS [FOLDER] -> JSON on stdout
Needs Linux, dbus-daemon and gnome-keyring-daemon. FOLDER must not exist yet; a
folder in memory (tmpfs) leaves the disk out of the numbers."""
import json,os,re,signal,sqlite3,statistics,subprocess as sp,sys,tempfile,threading,time,uuid
B,HIST,N=sys.argv[1],int(sys.argv[2]),int(sys.argv[3])
if len(sys.argv)>4: ROOT=sys.argv[4]; os.makedirs(ROOT)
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
    s=open(f'/proc/{pid}/status').read(); st=open(f'/proc/{pid}/stat').read().rsplit(')',1)[1].split()
    g=lambda k:int(re.search(k+r':\s+(\d+)',s)[1])
    ctx={}
    for t in os.listdir(f'/proc/{pid}/task'):
        try: ctx[t]=int(re.search(r'voluntary_ctxt_switches:\s+(\d+)',open(f'/proc/{pid}/task/{t}/status').read())[1])
        except (FileNotFoundError,ProcessLookupError): pass  # the thread ended meanwhile
    return {'rss_kb':g('VmRSS'),'threads':g('Threads'),'fds':len(os.listdir(f'/proc/{pid}/fd')),'cpu_s':(int(st[11])+int(st[12]))/100,'wakeups':ctx}
class User:
    def __init__(s,name):
        s.home=f'{ROOT}/{name}'; rt=f'{s.home}/rt'; os.makedirs(rt,0o700)
        s.env={'HOME':s.home,'XDG_RUNTIME_DIR':rt,'PATH':'/usr/bin:/bin','POSTQUAY_HOME':f'{s.home}/pq'}
        os.makedirs(s.home+'/pq',0o700)
        a=sp.run(['dbus-daemon','--session','--fork','--print-address=1','--print-pid=1'],env=s.env,capture_output=True,text=True).stdout.split()
        s.env['DBUS_SESSION_BUS_ADDRESS']=a[0]
        sp.run(['gnome-keyring-daemon','--unlock','--components=secrets'],input=b'x',env=s.env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        s.dir={}
    def run(s,*a,cwd=None,inp=None,ok=True):
        r=sp.run([B,*a],env=s.env,cwd=cwd or s.home,input=inp,capture_output=True,text=True)
        if ok and r.returncode: raise SystemExit(f'{a}: {r.returncode} {r.stdout[-600:]} {r.stderr[-600:]}')
        return r
    def start(s):
        t=time.monotonic(); s.p=sp.Popen([B,'service','start'],env=s.env,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        while '"state":"running"' not in s.run('service','status',ok=False).stdout.replace(' ',''): time.sleep(.005)
        return time.monotonic()-t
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
def disk(u): return sum(os.path.getsize(os.path.join(p,f)) for p,_,fs in os.walk(u.home+'/pq') for f in fs)
def timed(n,f):
    o=[]
    for _ in range(n): t=time.monotonic(); f(); o.append(time.monotonic()-t)
    return o
def idle(pid,secs=20):
    a=proc(pid); time.sleep(secs); b=proc(pid)
    return {'cpu_percent':round((b['cpu_s']-a['cpu_s'])/secs*100,2),'wakeups_per_s':round(sum(n-a['wakeups'].get(t,0) for t,n in b['wakeups'].items())/secs,1),'rss_kb':b['rss_kb'],'threads':b['threads'],'fds':b['fds']}
R['binary_bytes']=os.path.getsize(B)
u=User('local'); R['cli_version']=pct(timed(50,lambda:u.run('--version')))
R['service_start_ms']=round(u.start()*1000,1)
u.here('a','bench','api','--local'); u.here('b','bench','web','--local')
R['idle_empty']=idle(u.p.pid)
R['run_wrapper']=pct(timed(30,lambda:u.run('run','true',cwd=u.dir['api'])))
R['local_send_empty']=pct(u.sends('api','web',N))
d0=disk(u); c0=u.db().execute('select count(*) from messages').fetchone()[0]
FAILED=[]
def fill(k):
    try: u.sends('api','web',k,'x'*1000)
    except BaseException as e: FAILED.append(e)  # a thread may not end the program
t=time.monotonic(); W=8; ts=[threading.Thread(target=fill,args=(HIST//W,)) for _ in range(W)]; [x.start() for x in ts]; [x.join() for x in ts]; dt=time.monotonic()-t
if FAILED: raise SystemExit(f'fill: {FAILED[0]}')
c1=u.db().execute('select count(*) from messages').fetchone()[0]
if c1-c0!=HIST//W*W: raise SystemExit(f'fill: {c1-c0} of {HIST//W*W} messages are stored')
R['concurrent']={'senders':W,'sent':HIST//W*W,'stored':c1-c0,'per_s':round((c1-c0)/dt,1)}
R['disk_bytes_per_1000B_message']=round((disk(u)-d0)/max(1,c1-c0))
R['history']=c1
R['local_send_history']=pct(u.sends('api','web',N))
R['inbox']=pct(u.batch('web',[[['agent','inbox','--json'],'']]*30))
R['service_status']=pct(timed(30,lambda:u.run('service','status')))
R['idle_history']=idle(u.p.pid)
t=time.monotonic(); u.p.send_signal(signal.SIGKILL); u.p.wait(); R['restart_after_kill_ms']=round(u.start()*1000,1)
R['kept_after_kill']=u.db().execute('select count(*) from messages').fetchone()[0]
u.run('service','stop'); u.p.wait()
# remote
sv=f'{ROOT}/server'; os.makedirs(sv+'/data',0o700)
open(sv+'/server.toml','w').write(f'[server]\ndata_dir = "{sv}/data"\nlisten = "127.0.0.1:8799"\n'); os.chmod(sv+'/server.toml',0o600)
se={'HOME':sv,'PATH':'/usr/bin:/bin','POSTQUAY_SERVER_CONFIG':sv+'/server.toml'}
def srv(*a):
    r=sp.run([B,'server',*a,'--json'],env=se,capture_output=True,text=True)
    if r.returncode: raise SystemExit(f'{a} {r.stdout} {r.stderr}')
    return json.loads(r.stdout)
def serve():
    t=time.monotonic(); p=sp.Popen([B,'serve'],env=se,stdin=sp.DEVNULL,stdout=open(sv+'/log','a'),stderr=sp.STDOUT)
    while sp.run(['curl','-fs','-o','/dev/null','http://127.0.0.1:8799/readyz']).returncode: time.sleep(.01)
    return p,time.monotonic()-t
p,_=serve()
link=lambda o:(o.get('data') or o)['link']
L1=link(srv('setup','--organisation','Acme','--name','Sam','--address','http://127.0.0.1:8799')); L2=link(srv('invite','Maya'))
sam,maya=User('sam'),User('maya')
for x,l in((sam,L1),(maya,L2)): x.start(); x.run('connect',l,'--yes')
prof=json.loads(sam.run('profile','list','--json',ok=False).stdout or '{}')
sam.here('api','checkout','api'); maya.here('web','checkout','web'); time.sleep(2)
R['remote_send']=pct(sam.sends('api','web',N//2))
q=lambda:maya.db().execute('select count(*) from messages').fetchone()[0]
def counts(): return sam.db().execute('select count(*) from messages').fetchone()[0],q()
def settled(secs=30):
    """Wait until everything that was sent has arrived."""
    t=time.monotonic()
    while len(set(counts()))>1:
        if time.monotonic()-t>secs: raise SystemExit(f'sent and arrived differ: {counts()}')
        time.sleep(.05)
settled(); lat=[]; late=0
for _ in range(60):
    sent=json.loads(sam.send('api','web').stdout); m=(sent.get('data') or sent)['message_id']; t=time.monotonic()
    here=lambda:maya.db().execute('select 1 from messages where message_id=?',(m,)).fetchone()
    while not (found:=here()) and time.monotonic()-t<10: time.sleep(.002)
    if found: lat.append(time.monotonic()-t)
    else: late+=1  # never mixed with the measured ones
R['remote_arrival_after_send_returns']={**pct(lat),'not_within_10_s':late} if lat else {'not_within_10_s':late}
settled(); R['remote_counts']=dict(zip(('sam','maya'),counts()))
R['server_idle_two_clients']=idle(p.pid); R['client_idle_remote']=idle(sam.p.pid)
p.send_signal(signal.SIGKILL); p.wait(); p,s2=serve(); R['server_start_ms']=round(s2*1000,1)
t=time.monotonic(); r=1
while r and time.monotonic()-t<60: r=sam.send('api','web',ok=False).returncode
R['send_works_after_server_restart_s']=round(time.monotonic()-t,2)
for x in(sam,maya): x.run('service','stop'); x.p.wait()
p.send_signal(signal.SIGTERM); t=time.monotonic(); p.wait(); R['server_stop_ms']=round((time.monotonic()-t)*1000,1)
print(json.dumps(R,indent=1))
