'use strict';
// Unit and end-to-end tests for benchmark-lib.cjs and benchmark-electron.cjs.
// Pure Node.js assert, no external npm dependencies.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const {
  THRESHOLDS,
  summarizeSeries,
  compareMetric,
  parseStartupPerfMarks,
  evaluateBenchmark,
  renderMarkdownReport,
} = require('./benchmark-lib.cjs');

// 1. Threshold constants match Ticket #308 / Spec #307.
assert.equal(THRESHOLDS.coldStartRatioMax, 0.8);
assert.equal(THRESHOLDS.warmStartRatioMax, 0.8);
assert.equal(THRESHOLDS.secondWindowRatioMax, 0.75);
assert.equal(THRESHOLDS.memorySteadyRatioMax, 0.7);
assert.equal(THRESHOLDS.memoryWindowDeltaRatioMax, 0.75);
assert.equal(THRESHOLDS.installerSizeRatioMax, 0.6);
assert.equal(THRESHOLDS.extractedSizeRatioMax, 0.6);

// 2. Statistical aggregation (median, p90, min, max, mean).
{
  const stats = summarizeSeries([500, 100, 300, 200, 400]);
  assert.equal(stats.count, 5);
  assert.equal(stats.min, 100);
  assert.equal(stats.max, 500);
  assert.equal(stats.median, 300);
  // Linear interpolation at p=0.9 for sorted [100,200,300,400,500]: idx = 3.6 => 460
  assert.equal(stats.p90, 460);
  assert.equal(stats.mean, 300);

  const even = summarizeSeries([10, 40, 20, 30]);
  assert.equal(even.median, 25);
  assert.equal(even.p90, 37);
  assert.equal(even.count, 4);

  assert.equal(summarizeSeries([]), null);
  assert.equal(summarizeSeries([NaN, null, undefined]), null);
}

// 3. Single metric comparison PASS / FAIL / SKIPPED.
{
  const pass = compareMetric(700, 1000, 0.8, 'ms', '冷启动', 'coldStart');
  assert.equal(pass.status, 'PASS');
  assert.equal(pass.ratio, 0.7);
  assert.equal(pass.relativePercent, 70);
  assert.equal(pass.savingsPercent, 30);

  const boundary = compareMetric(800, 1000, 0.8, 'ms', '冷启动', 'coldStart');
  assert.equal(boundary.status, 'PASS');

  const fail = compareMetric(801, 1000, 0.8, 'ms', '冷启动', 'coldStart');
  assert.equal(fail.status, 'FAIL');

  const skipped = compareMetric(null, 1000, 0.8, 'ms', '冷启动', 'coldStart');
  assert.equal(skipped.status, 'SKIPPED');
  assert.equal(skipped.ratio, null);
}

// 4. Parse native-vscode last-startup-perf.json format.
{
  const parsed = parseStartupPerfMarks({
    marks: [
      ['P1 process-start', 0],
      ['P3 bridge-ready', 120],
      ['P6 window-ready', 640],
      ['code/didStartWorkbench', 890],
    ],
  });
  assert.equal(parsed.windowReadyMs, 640);
  assert.equal(parsed.didStartWorkbenchMs, 890);
  assert.equal(parsed.map['P3 bridge-ready'], 120);
  assert.equal(parseStartupPerfMarks(null), null);
}

// 5. Full 4-dimension evaluation: all PASS.
const passingSamples = {
  meta: {
    platform: 'win32',
    arch: 'x64',
    timestamp: '2027-01-02T00:00:00Z',
    runs: 5,
    settleMs: 40000,
    workspace: 'C:\\bench\\repo',
  },
  native: {
    coldStartMs: [1200, 1300, 1250, 1400, 1150],
    warmStartMs: [700, 720, 710, 730, 690],
    secondWindowMs: [600, 620, 610, 630, 590],
    memorySteadyPrivateBytes: [280e6, 290e6, 285e6, 295e6, 275e6],
    memorySteadyRoles: { host: 45e6, browser: 70e6, renderer: 90e6, gpu: 30e6, extensionHost: 50e6 },
    memoryWindowDeltaPrivateBytes: [120e6, 130e6, 125e6, 135e6, 115e6],
    installerBytes: 90e6,
    extractedBytes: 240e6,
  },
  electron: {
    coldStartMs: [2000, 2100, 2050, 2200, 1950],
    warmStartMs: [1000, 1020, 1010, 1030, 990],
    secondWindowMs: [900, 920, 910, 930, 890],
    memorySteadyPrivateBytes: [450e6, 460e6, 455e6, 465e6, 445e6],
    memorySteadyRoles: { main: 90e6, renderer: 180e6, gpu: 65e6, extensionHost: 120e6 },
    memoryWindowDeltaPrivateBytes: [200e6, 210e6, 205e6, 215e6, 195e6],
    installerBytes: 180e6,
    extractedBytes: 450e6,
  },
};

{
  const report = evaluateBenchmark(passingSamples);
  assert.equal(report.overallStatus, 'PASS');
  assert.equal(report.summary.passed, 7);
  assert.equal(report.summary.failed, 0);
  assert.equal(report.summary.skipped, 0);
  assert.equal(report.checks.coldStart.status, 'PASS');
  assert.equal(report.checks.warmStart.status, 'PASS');
  assert.equal(report.checks.secondWindow.status, 'PASS');
  assert.equal(report.checks.memorySteady.status, 'PASS');
  assert.equal(report.checks.memoryWindowDelta.status, 'PASS');
  assert.equal(report.checks.installerSize.status, 'PASS');
  assert.equal(report.checks.extractedSize.status, 'PASS');

  const md = renderMarkdownReport(report);
  assert.match(md, /PASS/);
  assert.match(md, /PrivateUsage/);
  assert.match(md, /code\/didStartWorkbench/);
  assert.match(md, /extensionHost/);
}

// 6. Reject raw RSS memory metric mode.
assert.throws(
  () => evaluateBenchmark({ ...passingSamples, memoryMetric: 'rss' }),
  /PrivateUsage/i
);

// 7. Partial FAIL scenario marks overallStatus as FAIL.
{
  const failing = JSON.parse(JSON.stringify(passingSamples));
  failing.native.memorySteadyPrivateBytes = [400e6, 410e6, 405e6, 415e6, 395e6]; // ~89% > 70%
  failing.native.installerBytes = 130e6; // ~72% > 60%
  const report = evaluateBenchmark(failing);
  assert.equal(report.overallStatus, 'FAIL');
  assert.equal(report.checks.memorySteady.status, 'FAIL');
  assert.equal(report.checks.installerSize.status, 'FAIL');
  assert.equal(report.summary.failed, 2);
  assert.equal(report.summary.passed, 5);
  const md = renderMarkdownReport(report);
  assert.match(md, /FAIL/);
}

// 8. End-to-end offline CLI run via --from-samples.
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'bench-308-'));
try {
  const samplesPath = path.join(tmpDir, 'samples.json');
  const outDir = path.join(tmpDir, 'out');
  fs.writeFileSync(samplesPath, JSON.stringify(passingSamples, null, 2));

  execFileSync(
    process.execPath,
    [
      path.join(__dirname, 'benchmark-electron.cjs'),
      '--from-samples', samplesPath,
      '--out-dir', outDir,
    ],
    { encoding: 'utf8' }
  );

  const jsonPath = path.join(outDir, 'benchmark-report.json');
  const mdPath = path.join(outDir, 'benchmark-report.md');
  assert.ok(fs.existsSync(jsonPath), 'benchmark-report.json missing');
  assert.ok(fs.existsSync(mdPath), 'benchmark-report.md missing');

  const written = JSON.parse(fs.readFileSync(jsonPath, 'utf8'));
  assert.equal(written.overallStatus, 'PASS');
  assert.equal(written.summary.passed, 7);

  const md = fs.readFileSync(mdPath, 'utf8');
  assert.match(md, /benchmark|基准/i);
  assert.match(md, /PASS/);
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}

console.log('Benchmark suite tests passed');
