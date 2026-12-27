import json,subprocess,sys,time
b,cmds=json.load(sys.stdin); out=[]
for args,inp in cmds:
    t=time.time(); r=subprocess.run([b,*args],input=inp,capture_output=True,text=True,pass_fds=(3,)); out.append(time.time()-t)
    if r.returncode: sys.exit(f'{args}: {r.stdout[-400:]} {r.stderr[-400:]}')
print(json.dumps(out))
