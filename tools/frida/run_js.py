import frida
import json
import os
import sys
import time

js_path = sys.argv[1]
pid = int(sys.argv[2])
duration = int(sys.argv[3]) if len(sys.argv) > 3 else 60
here = os.path.dirname(os.path.abspath(__file__))
outdir = os.path.join(here, 'captures')
os.makedirs(outdir, exist_ok=True)
logpath = os.path.join(outdir, 'scan_contact.jsonl')
source = open(js_path, 'r', encoding='utf-8').read()

def write(payload):
    with open(logpath, 'a', encoding='utf-8') as f:
        f.write(json.dumps(payload, ensure_ascii=False) + '\n')

def on_message(message, data):
    if message.get('type') == 'send':
        payload = message.get('payload', {})
        print('[frida]', json.dumps(payload, ensure_ascii=False)[:2000], flush=True)
        write(payload)
    else:
        print('[frida-error]', message, flush=True)
        write({'event': 'frida-error', 'message': str(message)})

device = frida.get_local_device()
session = device.attach(pid)
script = session.create_script(source)
script.on('message', on_message)
script.load()
print('attached', pid, flush=True)
time.sleep(duration)
try:
    script.unload()
except Exception:
    pass
session.detach()
