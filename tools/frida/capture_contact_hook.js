// 只读 Frida 脚本：抓联系人卡片打开时的 SQLite prepare/step 结果。
// 不修改微信内存，只记录 SQL 和返回行。
const base = Process.getModuleByName('Weixin.dll').base;
send({ event: 'start', base: base.toString(), pid: Process.id });

const colCount = new NativeFunction(base.add(0x5A41270), 'int', ['pointer']);
const colName = new NativeFunction(base.add(0x5A41900), 'pointer', ['pointer', 'int']);
const colText = new NativeFunction(base.add(0x5A41690), 'pointer', ['pointer', 'int']);

function readString(ptr, limit) {
  if (ptr.isNull()) return '';
  try {
    return ptr.readUtf8String(limit || 2048) || '';
  } catch (e) {
    return '<err:' + e.message + '>';
  }
}

function sendPrepare(sql) {
  const text = String(sql || '').replace(/\r/g, ' ').replace(/\n/g, ' ').slice(0, 1000);
  if (text) send({ event: 'prepare', sql: text });
}

try {
  Interceptor.attach(base.add(0x5A6C5F0), {
    onEnter(args) {
      sendPrepare(readString(args[1], 1024));
    }
  });
  send({ event: 'hooked', name: 'prepare', addr: base.add(0x5A6C5F0).toString() });
} catch (e) {
  send({ event: 'hook-error', name: 'prepare', error: e.message });
}

try {
  Interceptor.attach(base.add(0x5A402F0), {
    onEnter(args) {
      this.stmt = args[0];
    },
    onLeave(retval) {
      if (retval.toInt32() !== 100) return;
      let count = 0;
      try {
        count = colCount(this.stmt);
      } catch (e) {
        return;
      }
      if (count <= 0 || count > 64) return;
      const row = {};
      let interesting = false;
      for (let i = 0; i < count; i++) {
        const name = readString(colName(this.stmt, i), 256);
        const value = readString(colText(this.stmt, i), 2048);
        if (!name && !value) continue;
        row[name || ('col_' + i)] = value;
        const lower = (name + ' ' + value).toLowerCase();
        if (lower.indexOf('wxid_') >= 0 || lower.indexOf('avatar') >= 0 ||
            lower.indexOf('nick') >= 0 || lower.indexOf('http://') >= 0 ||
            lower.indexOf('https://') >= 0 || lower.indexOf('username') >= 0) {
          interesting = true;
        }
      }
      if (interesting) send({ event: 'row', row });
    }
  });
  send({ event: 'hooked', name: 'step', addr: base.add(0x5A402F0).toString() });
} catch (e) {
  send({ event: 'hook-error', name: 'step', error: e.message });
}

setTimeout(function () {
  send({ event: 'done' });
}, 120000);
