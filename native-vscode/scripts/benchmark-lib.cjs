'use strict';
// Pure statistics, threshold evaluation, and report rendering for the
// four-dimensional native-vscode vs. Electron VS Code benchmark (Ticket #308 / Spec #307).
// Zero platform or filesystem dependencies.

const THRESHOLDS = Object.freeze({
  coldStartRatioMax: 0.8,
  warmStartRatioMax: 0.8,
  secondWindowRatioMax: 0.75,
  memorySteadyRatioMax: 0.7,
  memoryWindowDeltaRatioMax: 0.75,
  installerSizeRatioMax: 0.6,
  extractedSizeRatioMax: 0.6,
});

function round(value, digits = 4) {
  if (!Number.isFinite(value)) return null;
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

/**
 * Linear-interpolated percentile on an already sorted numeric array.
 */
function percentileSorted(sorted, p) {
  if (sorted.length === 0) return null;
  if (sorted.length === 1) return sorted[0];
  const idx = p * (sorted.length - 1);
  const lo = Math.floor(idx);
  const hi = Math.ceil(idx);
  if (lo === hi) return sorted[lo];
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (idx - lo);
}

/**
 * Summarizes a numeric sample series with count, min, max, median, p90, mean.
 */
function summarizeSeries(rawValues) {
  if (!Array.isArray(rawValues)) return null;
  const values = rawValues.filter((v) => typeof v === 'number' && Number.isFinite(v));
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const sum = sorted.reduce((acc, v) => acc + v, 0);
  return {
    count: sorted.length,
    min: sorted[0],
    max: sorted[sorted.length - 1],
    median: round(percentileSorted(sorted, 0.5), 2),
    p90: round(percentileSorted(sorted, 0.9), 2),
    mean: round(sum / sorted.length, 2),
    values: sorted,
  };
}

/**
 * Compares a single native-vscode metric against Electron with a maximum allowed ratio.
 */
function compareMetric(nativeVal, electronVal, thresholdRatio, unit, label, id) {
  const valid =
    typeof nativeVal === 'number' &&
    Number.isFinite(nativeVal) &&
    typeof electronVal === 'number' &&
    Number.isFinite(electronVal) &&
    electronVal > 0;

  if (!valid) {
    return {
      id,
      label,
      unit,
      status: 'SKIPPED',
      native: typeof nativeVal === 'number' && Number.isFinite(nativeVal) ? nativeVal : null,
      electron: typeof electronVal === 'number' && Number.isFinite(electronVal) ? electronVal : null,
      ratio: null,
      relativePercent: null,
      savingsPercent: null,
      thresholdRatio,
    };
  }

  const ratio = nativeVal / electronVal;
  return {
    id,
    label,
    unit,
    status: ratio <= thresholdRatio ? 'PASS' : 'FAIL',
    native: nativeVal,
    electron: electronVal,
    ratio: round(ratio, 4),
    relativePercent: round(ratio * 100, 2),
    savingsPercent: round((1 - ratio) * 100, 2),
    thresholdRatio,
  };
}

/**
 * Parses `<data_root>/rust-host/last-startup-perf.json` written by native-vscode host.
 */
function parseStartupPerfMarks(payload) {
  if (!payload || !Array.isArray(payload.marks)) return null;
  const marks = [];
  const map = {};
  for (const entry of payload.marks) {
    if (!Array.isArray(entry) || typeof entry[0] !== 'string') continue;
    const ms = Number(entry[1]);
    if (!Number.isFinite(ms)) continue;
    marks.push([entry[0], ms]);
    map[entry[0]] = ms;
  }
  if (marks.length === 0) return null;
  return {
    marks,
    map,
    windowReadyMs: map['P6 window-ready'] ?? null,
    didStartWorkbenchMs: map['code/didStartWorkbench'] ?? null,
    didLoadExtensionsMs: map['code/didLoadExtensions'] ?? null,
  };
}

function scalarOrMedian(value) {
  if (typeof value === 'number' && Number.isFinite(value)) {
    return { stat: null, representative: value };
  }
  const stat = summarizeSeries(value);
  return { stat, representative: stat ? stat.median : null };
}

/**
 * Evaluates all four benchmark dimensions against Spec #307 relative thresholds.
 */
function evaluateBenchmark(samples, opts = {}) {
  if (!samples || typeof samples !== 'object') {
    throw new TypeError('samples must be an object');
  }
  if (samples.memoryMetric && String(samples.memoryMetric).toLowerCase() === 'rss') {
    throw new Error('Raw RSS memory metric is forbidden; use PrivateUsage (Private Bytes) process-tree totals');
  }

  const thresholds = { ...THRESHOLDS, ...(opts.thresholds || {}) };
  const native = samples.native || {};
  const electron = samples.electron || {};

  const nativeStats = {
    coldStartMs: summarizeSeries(native.coldStartMs),
    warmStartMs: summarizeSeries(native.warmStartMs),
    secondWindowMs: summarizeSeries(native.secondWindowMs),
    memorySteadyPrivateBytes: summarizeSeries(native.memorySteadyPrivateBytes),
    memoryWindowDeltaPrivateBytes: summarizeSeries(native.memoryWindowDeltaPrivateBytes),
  };
  const electronStats = {
    coldStartMs: summarizeSeries(electron.coldStartMs),
    warmStartMs: summarizeSeries(electron.warmStartMs),
    secondWindowMs: summarizeSeries(electron.secondWindowMs),
    memorySteadyPrivateBytes: summarizeSeries(electron.memorySteadyPrivateBytes),
    memoryWindowDeltaPrivateBytes: summarizeSeries(electron.memoryWindowDeltaPrivateBytes),
  };

  const nativeInstaller = scalarOrMedian(native.installerBytes);
  const electronInstaller = scalarOrMedian(electron.installerBytes);
  const nativeExtracted = scalarOrMedian(native.extractedBytes);
  const electronExtracted = scalarOrMedian(electron.extractedBytes);

  const checks = {
    coldStart: compareMetric(
      nativeStats.coldStartMs?.median ?? null,
      electronStats.coldStartMs?.median ?? null,
      thresholds.coldStartRatioMax,
      'ms',
      '冷启动 code/didStartWorkbench',
      'coldStart'
    ),
    warmStart: compareMetric(
      nativeStats.warmStartMs?.median ?? null,
      electronStats.warmStartMs?.median ?? null,
      thresholds.warmStartRatioMax,
      'ms',
      '热启动 code/didStartWorkbench',
      'warmStart'
    ),
    secondWindow: compareMetric(
      nativeStats.secondWindowMs?.median ?? null,
      electronStats.secondWindowMs?.median ?? null,
      thresholds.secondWindowRatioMax,
      'ms',
      '二次开窗 code/didStartWorkbench',
      'secondWindow'
    ),
    memorySteady: compareMetric(
      nativeStats.memorySteadyPrivateBytes?.median ?? null,
      electronStats.memorySteadyPrivateBytes?.median ?? null,
      thresholds.memorySteadyRatioMax,
      'bytes',
      '稳态常驻内存 (整树 PrivateUsage)',
      'memorySteady'
    ),
    memoryWindowDelta: compareMetric(
      nativeStats.memoryWindowDeltaPrivateBytes?.median ?? null,
      electronStats.memoryWindowDeltaPrivateBytes?.median ?? null,
      thresholds.memoryWindowDeltaRatioMax,
      'bytes',
      '多窗口内存增量 Δ (PrivateUsage)',
      'memoryWindowDelta'
    ),
    installerSize: compareMetric(
      nativeInstaller.representative,
      electronInstaller.representative,
      thresholds.installerSizeRatioMax,
      'bytes',
      '安装包体积 (Setup / ZIP)',
      'installerSize'
    ),
    extractedSize: compareMetric(
      nativeExtracted.representative,
      electronExtracted.representative,
      thresholds.extractedSizeRatioMax,
      'bytes',
      '解压目录占用',
      'extractedSize'
    ),
  };

  // Attach P90 / range details for richer reporting.
  const seriesKeys = {
    coldStart: 'coldStartMs',
    warmStart: 'warmStartMs',
    secondWindow: 'secondWindowMs',
    memorySteady: 'memorySteadyPrivateBytes',
    memoryWindowDelta: 'memoryWindowDeltaPrivateBytes',
  };
  for (const [checkKey, statKey] of Object.entries(seriesKeys)) {
    checks[checkKey].nativeStats = nativeStats[statKey];
    checks[checkKey].electronStats = electronStats[statKey];
  }

  const allChecks = Object.values(checks);
  const passed = allChecks.filter((c) => c.status === 'PASS').length;
  const failed = allChecks.filter((c) => c.status === 'FAIL').length;
  const skipped = allChecks.filter((c) => c.status === 'SKIPPED').length;

  let overallStatus = 'SKIPPED';
  if (failed > 0) overallStatus = 'FAIL';
  else if (passed > 0) overallStatus = 'PASS';

  return {
    schemaVersion: 1,
    memoryMetric: 'PrivateUsage',
    meta: samples.meta || {},
    thresholds,
    overallStatus,
    summary: { passed, failed, skipped, total: allChecks.length },
    checks,
    roles: {
      native: native.memorySteadyRoles || null,
      electron: electron.memorySteadyRoles || null,
    },
    startupPerf: parseStartupPerfMarks(native.startupPerf || null),
  };
}

function formatBytesMiB(bytes) {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes)) return '-';
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

function formatValue(val, unit) {
  if (typeof val !== 'number' || !Number.isFinite(val)) return '-';
  if (unit === 'bytes') return formatBytesMiB(val);
  if (unit === 'ms') return `${Math.round(val)} ms`;
  return String(val);
}

function formatCellWithP90(check, side) {
  const stats = side === 'native' ? check.nativeStats : check.electronStats;
  const primary = side === 'native' ? check.native : check.electron;
  if (stats) {
    return `${formatValue(stats.median, check.unit)} (P90: ${formatValue(stats.p90, check.unit)})`;
  }
  return formatValue(primary, check.unit);
}

function renderRoleTable(title, roles) {
  if (!roles || typeof roles !== 'object' || Object.keys(roles).length === 0) return '';
  const lines = [
    `### ${title}`,
    '',
    '| 进程角色 | PrivateUsage |',
    '|---|---|',
  ];
  for (const [role, bytes] of Object.entries(roles)) {
    lines.push(`| \`${role}\` | ${formatBytesMiB(bytes)} |`);
  }
  lines.push('');
  return lines.join('\n');
}

/**
 * Renders an evaluation report as Markdown.
 */
function renderMarkdownReport(report) {
  const meta = report.meta || {};
  const lines = [
    '# native-vscode vs Electron 四维同机对比基准报告',
    '',
    `- **总判定**：**${report.overallStatus}**（PASS: ${report.summary.passed} / FAIL: ${report.summary.failed} / SKIPPED: ${report.summary.skipped}）`,
    `- **内存口径**：\`${report.memoryMetric}\`（整棵进程树 Private Bytes，禁止 raw RSS 求和）`,
    `- **环境**：platform=\`${meta.platform || '-'}\`, arch=\`${meta.arch || '-'}\`, runs=${meta.runs ?? '-'}, settleMs=${meta.settleMs ?? '-'}`,
  ];
  if (meta.workspace) lines.push(`- **工作区**：\`${meta.workspace}\``);
  if (meta.timestamp) lines.push(`- **采集时间**：\`${meta.timestamp}\``);
  lines.push('');

  lines.push(
    '## 四维阈值对比',
    '',
    '| 指标 | native-vscode | Electron | 相对 Electron | 节省 | 阈值上限 | 状态 |',
    '|---|---:|---:|---:|---:|---:|:---:|'
  );

  for (const check of Object.values(report.checks)) {
    const rel = check.relativePercent != null ? `${check.relativePercent.toFixed(1)}%` : '-';
    const sav = check.savingsPercent != null ? `${check.savingsPercent >= 0 ? '+' : ''}${check.savingsPercent.toFixed(1)}%` : '-';
    const thr = `≤ ${(check.thresholdRatio * 100).toFixed(0)}%`;
    lines.push(
      `| ${check.label} | ${formatCellWithP90(check, 'native')} | ${formatCellWithP90(check, 'electron')} | ${rel} | ${sav} | ${thr} | **${check.status}** |`
    );
  }
  lines.push('');

  const nativeRoleTable = renderRoleTable('native-vscode 稳态内存角色明细', report.roles?.native);
  const electronRoleTable = renderRoleTable('Electron 稳态内存角色明细', report.roles?.electron);
  if (nativeRoleTable) lines.push(nativeRoleTable);
  if (electronRoleTable) lines.push(electronRoleTable);

  return lines.join('\n').trimEnd() + '\n';
}

module.exports = {
  THRESHOLDS,
  summarizeSeries,
  compareMetric,
  parseStartupPerfMarks,
  evaluateBenchmark,
  formatBytesMiB,
  renderMarkdownReport,
};
