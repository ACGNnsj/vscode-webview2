'use strict';

// Verifies that a built Windows PE binary does not dynamically import MSVC
// runtime DLLs (VCRUNTIME140*.dll / MSVCP140*.dll), which are absent on clean
// Windows Sandbox images and cause modal loader errors during silent installs.

const fs = require('node:fs');

function listPeImports(filePath) {
  const data = fs.readFileSync(filePath);
  if (data.length < 0x40 || data[0] !== 0x4d || data[1] !== 0x5a) {
    throw new Error(`Not a valid PE file (missing MZ header): ${filePath}`);
  }
  const peOff = data.readUInt32LE(0x3c);
  if (data.toString('ascii', peOff, peOff + 4) !== 'PE\0\0') {
    throw new Error(`Not a valid PE file (missing PE signature): ${filePath}`);
  }
  const numSections = data.readUInt16LE(peOff + 6);
  const optSize = data.readUInt16LE(peOff + 20);
  const optOff = peOff + 24;
  const magic = data.readUInt16LE(optOff);
  const ddOff = optOff + (magic === 0x20b ? 112 : 96);
  const impRva = data.readUInt32LE(ddOff + 8);
  if (impRva === 0) return [];

  const secOff = optOff + optSize;
  const sections = [];
  for (let i = 0; i < numSections; i += 1) {
    const s = secOff + i * 40;
    const vsize = data.readUInt32LE(s + 8);
    const vaddr = data.readUInt32LE(s + 12);
    const rsize = data.readUInt32LE(s + 16);
    const rptr = data.readUInt32LE(s + 20);
    sections.push({ vaddr, size: Math.max(vsize, rsize), rptr });
  }
  const rvaToOff = (rva) => {
    const sec = sections.find((s) => rva >= s.vaddr && rva < s.vaddr + s.size);
    if (!sec) throw new Error(`RVA 0x${rva.toString(16)} outside PE sections`);
    return sec.rptr + (rva - sec.vaddr);
  };

  const dlls = [];
  let off = rvaToOff(impRva);
  while (off + 20 <= data.length) {
    const nameRva = data.readUInt32LE(off + 12);
    if (nameRva === 0) break;
    const noff = rvaToOff(nameRva);
    const end = data.indexOf(0, noff);
    dlls.push(data.toString('ascii', noff, end));
    off += 20;
  }
  return dlls;
}

const target = process.argv[2];
if (!target) {
  console.error('Usage: node check-pe-imports.cjs <path-to-exe>');
  process.exit(2);
}

const dlls = listPeImports(target);
const forbidden = dlls.filter((dll) => /^(vcruntime140|msvcp140|concrt140)/i.test(dll));
console.log(`PE imports (${dlls.length}): ${dlls.join(', ')}`);
if (forbidden.length > 0) {
  console.error(`ERROR: ${target} dynamically imports MSVC runtime DLL(s): ${forbidden.join(', ')}`);
  process.exit(1);
}
console.log(`OK: ${target} has no dynamic MSVC runtime DLL imports.`);
