import json,sys
# one line per transcript record that carries a prompt, a reply or a queue entry
for l in open(sys.argv[1]):
    r=json.loads(l); k=r.get('type'); at=(r.get('timestamp') or '')[11:19]
    flags={f:r[f] for f in('isMeta','origin','promptSource','turnOrigin','queuePriority') if f in r}
    if k=='user':
        c=r.get('message',{}).get('content')
        if isinstance(c,list):
            if any(b.get('type')=='tool_result' for b in c): continue
            shape='blocks'; text=' '.join(b.get('text','') for b in c)
        else: shape='string'; text=c
        print(at,'user',shape,repr(text[:28]),json.dumps(flags))
    elif k=='attachment' and r.get('attachment',{}).get('type')=='queued_command':
        a=r['attachment']; pr=a.get('prompt'); shape='string' if isinstance(pr,str) else 'blocks'
        text=pr if isinstance(pr,str) else ' '.join(b.get('text','') for b in pr)
        print(at,'attachment queued_command',shape,repr(text[:28]),json.dumps({x:y for x,y in a.items() if x not in('prompt','type','source_uuid','timestamp')}),json.dumps(flags))
    elif k=='queue-operation':
        print(at,'queue-operation',r.get('operation'),repr(str(r.get('content',''))[:28]))
    elif k=='assistant':
        for b in r['message']['content']:
            if b['type']=='text': print(at,'assistant text',repr(b['text'][:28]),'stop_reason=%s'%r['message'].get('stop_reason'))
            if b['type']=='tool_use': print(at,'assistant tool_use',b['name'])
