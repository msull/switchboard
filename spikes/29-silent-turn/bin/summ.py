import json,sys
log=sys.argv[1]
for l in open(log):
    at,ev,p=l.rstrip('\n').split('\t',2)
    p=json.loads(p)
    o=[at,ev]
    if ev=='UserPromptSubmit': o+=[repr(p['prompt'][:28]),'prompt_id=%s'%p.get('prompt_id','')[:8],'extra_keys=%s'%sorted(set(p)-{'cwd','hook_event_name','permission_mode','prompt','prompt_id','session_id','transcript_path','scratchpad_dir'})]
    if ev=='Stop': o+=['last=%r'%(p.get('last_assistant_message') or '')[:60],'prompt_id=%s'%p.get('prompt_id','')[:8],'bg=%d crons=%d'%(len(p.get('background_tasks') or []),len(p.get('session_crons') or []))]
    if ev in('PostToolUse','PermissionRequest'): o+=[p.get('tool_name')]
    if ev=='Notification': o+=[p.get('notification_type')]
    print(*o)
