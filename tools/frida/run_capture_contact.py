import frida
import json
import os
import sys
import time

pid = int(sys.argv[1]) if len(sys.argv) > 1 else 22176
duration = int(sys.argv[2]) if len(sys.argv) > 2 else 120
here = os.path.dirname(os.path.abspath(__file__))
outdir = os.path.join(here, 'captures')
os.makedirs(outdir, exist_ok=True)
logpath = os.path.join(outdir, 'contact_capture.jsonl')

with open(os.path.join(here, 'capture_contact_hook.js'), 'r', encoding='utf-8') as f:
    source = f.read()

def write(event):
    with open(logpath, 'a', encoding='utf-8') as f:
        f.write(json.dumps(event, ensure_ascii=False) + '\n')

def on_message(message, data):
    if message.get('type') == 'send':
        payload = message.get('payload', {})
        print('[frida]', json.dumps(payload, ensure_ascii=False), flush=True)
        write(payload)
    else:
        print('[frida-error]', message, flush=True)
        write({'event': 'frida-error', 'message': str(message)})

device = frida.get_local_device()
session = device.attach(pid)
script = session.create_script(source)
script.on('message', on_message)
script.load()
write({'event': 'attached', 'pid': pid})
print('attached', pid, 'duration', duration, flush=True)
time.sleep(duration)
try:
    script.unload()
except Exception:
    pass
session.detach()
write({'event': 'detached'})
print('detached', flush=True)
