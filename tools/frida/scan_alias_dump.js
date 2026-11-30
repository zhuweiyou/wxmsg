// 只读扫描：定位 BaiheVip666 所在联系人记录，并输出附近可打印文本/十六进制。
const base = Process.getModuleByName('Weixin.dll').base;
send({ event: 'start', base: base.toString(), pid: Process.id });
const target = 'BaiheVip666';
const pattern = Array.from(target).map(c => ('0' + c.charCodeAt(0).toString(16)).slice(-2)).join(' ');

function printable(chunk) {
  let out = '';
  for (let i = 0; i < chunk.length; i++) {
    const c = chunk[i];
    if (c >= 0x20 && c < 0x7f) out += String.fromCharCode(c);
    else if (c === 0 || c === 0x0a || c === 0x0d || c === 0x09) out += ' ';
  }
  return out.replace(/\s+/g, ' ').trim();
}

const ranges = Process.enumerateRanges('r--')
  .concat(Process.enumerateRanges('rw-'))
  .filter(r => r.size <= 0x4000000);
for (const range of ranges) {
  try {
    const hits = Memory.scanSync(range.base, range.size, pattern);
    for (const hit of hits) {
      const start = hit.address.sub(0x800);
      const len = 0x2000;
      let bytes = null;
      try { bytes = start.readByteArray(len); } catch (e) {}
      if (!bytes) continue;
      const arr = Array.from(new Uint8Array(bytes));
      const text = printable(arr);
      const wxids = text.match(/wxid_[A-Za-z0-9_-]+/g) || [];
      send({
        event: 'hit',
        address: hit.address.toString(),
        start: start.toString(),
        wxids: wxids,
        text: text.slice(0, 4000),
        hex: arr.map(x => ('0' + x.toString(16)).slice(-2)).join('')
      });
      break;
    }
  } catch (e) {}
}
send({ event: 'done' });
