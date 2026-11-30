// 只读 Frida 内存扫描：查找 wxid 字符串及其附近的 UTF-8 文本。
// 不修改任何内存。
const base = Process.getModuleByName('Weixin.dll').base;
send({ event: 'start', base: base.toString(), pid: Process.id });

const target = 'BaiheVip666';
function bytesOfAscii(s) {
  const out = [];
  for (let i = 0; i < s.length; i++) out.push(s.charCodeAt(i));
  return out;
}
const pattern = bytesOfAscii(target);

function printable(chunk) {
  let out = '';
  for (let i = 0; i < chunk.length; i++) {
    const c = chunk[i];
    if (c >= 0x20 && c < 0x7f) out += String.fromCharCode(c);
    else if (c === 0 || c === 0x0a || c === 0x0d) out += ' ';
  }
  return out.replace(/\s+/g, ' ').trim();
}

function scanRange(range) {
  try {
    const hits = Memory.scanSync(range.base, range.size, pattern.map(x => ('0' + x.toString(16)).slice(-2)).join(' '));
    for (const hit of hits) {
      let chunk = null;
      try { chunk = hit.address.sub(0x40).readByteArray(0x300); } catch (e) {}
      if (!chunk) continue;
      const arr = Array.from(new Uint8Array(chunk));
      send({
        event: 'hit',
        range: range.base.toString() + '-' + range.base.add(range.size).toString(),
        address: hit.address.toString(),
        strings: printable(arr)
      });
    }
  } catch (e) {
    // 大多数不可读范围会在这里失败，忽略。
  }
}

const ranges = Process.enumerateRanges('r--')
  .concat(Process.enumerateRanges('rw-'))
  .filter(r => r.size <= 0x8000000);
send({ event: 'ranges', count: ranges.length });
for (const range of ranges) scanRange(range);
send({ event: 'done', hits: 0 });
