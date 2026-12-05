#!/usr/bin/env node
'use strict';

// Derives the pnpm install roots of the built-in extensions from the upstream workspace.
//
// Upstream installs the built-in extensions as members of the main pnpm workspace and computes
// the product's `extensions/node_modules` layout from the lockfile (`build/lib/pnpmHoist.ts`).
// The isolated linker that upstream uses overflows the stack of pnpm's worker on this machine,
// and the hoisted linker puts the extensions' dependencies in the root `node_modules`, which
// upstream's build rejects (`build/lib/dependencies.ts`).
//
// This script gives the built-in extensions their own pnpm install roots, with lockfiles derived
// from the upstream one, so that upstream's build lays out their dependencies the way it
// expects: every install root holds the dependencies of the projects in its folder.

const fs = require('fs');
const path = require('path');

function fail(message) {
	console.error(message);
	process.exit(1);
}

const args = process.argv.slice(2);
const sourceIndex = args.indexOf('--source');
if (sourceIndex === -1) {
	fail('usage: derive-pnpm-install-roots.cjs --source <vscode checkout> [--node-linker isolated|hoisted]');
}
const source = path.resolve(args[sourceIndex + 1]);
const linkerIndex = args.indexOf('--node-linker');
const linker = linkerIndex === -1 ? 'isolated' : args[linkerIndex + 1];

const lockfilePath = path.join(source, 'pnpm-lock.yaml');
const workspacePath = path.join(source, 'pnpm-workspace.yaml');
const dirsPath = path.join(source, 'build', 'npm', 'dirs.ts');

const read = file => fs.readFileSync(file, 'utf8');
const write = (file, content) => { fs.mkdirSync(path.dirname(file), { recursive: true }); fs.writeFileSync(file, content); };
const linesOf = text => text.split(/\r?\n/);
const eolOf = text => (text.includes('\r\n') ? '\r\n' : '\n');
const join = (lines, eol) => lines.join(eol);

/** The upstream lockfile has a document per install root: the pnpm package manager, then the workspace. */
function splitDocuments(text) {
	const lines = linesOf(text);
	const eol = eolOf(text);
	const starts = [];
	lines.forEach((line, index) => { if (/^---\s*$/.test(line)) { starts.push(index); } });
	const docs = [];
	for (let i = 0; i < starts.length; i++) {
		const end = i + 1 < starts.length ? starts[i + 1] : lines.length;
		docs.push(join(lines.slice(starts[i] + 1, end), eol));
	}
	return docs;
}

/** The blocks of the `importers` section of a lockfile document, by importer path. */
function splitImporters(document) {
	const lines = linesOf(document);
	const start = lines.indexOf('importers:');
	if (start === -1) { fail('the lockfile has no importers section'); }
	let end = start + 1;
	while (end < lines.length && !/^[A-Za-z]/.test(lines[end])) { end++; }
	const importers = new Map();
	let key;
	let block = [];
	for (const line of lines.slice(start + 1, end)) {
		const match = /^ {2}(\S.*):\s*$/.exec(line);
		if (match) {
			if (key !== undefined) { importers.set(key, block.join('\n')); }
			key = match[1].replace(/^'(.*)'$/, '$1');
			block = [line];
		} else if (key !== undefined) {
			block.push(line);
		}
	}
	if (key !== undefined) { importers.set(key, block.join('\n')); }
	return { lines, start, end, importers };
}

/** The lockfile document with the importers replaced by `selected`, keyed by their new path. */
function withImporters(document, selected) {
	const { lines, start, end, importers } = splitImporters(document);
	const eol = eolOf(document);
	const blocks = [];
	for (const [oldKey, newKey] of selected) {
		const block = importers.get(oldKey);
		if (block === undefined) { fail(`the lockfile has no importer ${oldKey}`); }
		const key = newKey === '.' ? '.' : `'${newKey}'`;
		blocks.push(block.replace(/^ {2}\S.*:(\s*)$/m, `  ${key}:$1`));
	}
	return join([...lines.slice(0, start + 1), ...blocks, ...lines.slice(end)], eol);
}

/** Removes the `key` and its value from a lockfile document. */
function withoutKey(document, key) {
	const lines = linesOf(document);
	const eol = eolOf(document);
	const index = lines.findIndex(line => line.startsWith(`${key}:`));
	if (index === -1) { return document; }
	let end = index + 1;
	while (end < lines.length && (/^ {2}\S/.test(lines[end]) || lines[end] === '')) { end++; }
	return join([...lines.slice(0, index), ...lines.slice(end)], eol);
}

const lockfile = read(lockfilePath);
const lockfileEol = eolOf(lockfile);
const documents = splitDocuments(lockfile);
const pnpmDocument = documents[0];
const workspaceDocument = documents[documents.length - 1];

const { importers } = splitImporters(workspaceDocument);
const isCopilot = key => key === 'extensions/copilot' || key.startsWith('extensions/copilot/');
const isExtension = key => key === 'extensions' || key.startsWith('extensions/');
const rootImporters = [];
const extensionImporters = [];
const copilotImporters = [];
for (const key of importers.keys()) {
	if (isCopilot(key)) { copilotImporters.push([key, key === 'extensions/copilot' ? '.' : key.slice('extensions/copilot/'.length)]); }
	else if (isExtension(key)) { extensionImporters.push([key, key === 'extensions' ? '.' : key.slice('extensions/'.length)]); }
	else { rootImporters.push([key, key]); }
}

/** The path of the keytar mock, relative to the repository root, as the lockfile and the workspace file record it. */
const keytarPath = 'extensions/microsoft-authentication/packageMocks/keytar';

/** Rewrites the paths of the keytar mock, which are relative to the install root. */
function rewriteKeytar(text, root) {
	const relative = root === '' ? keytarPath : path.posix.relative(root, keytarPath);
	return text.split(keytarPath).join(relative);
}

/** The `packages` list of a workspace file, and the lines of the file. */
function workspacePackages(text) {
	const lines = linesOf(text);
	const start = lines.indexOf('packages:');
	if (start === -1) { fail('the workspace file has no packages list'); }
	let end = start + 1;
	while (end < lines.length && lines[end].startsWith('  - ')) { end++; }
	const packages = lines.slice(start + 1, end).map(line => line.slice('  - '.length).replace(/^'(.*)'$/, '$1'));
	return { packages, lines, start, end };
}

function workspaceWith(text, { packages, linker, root, patched }) {
	const eol = eolOf(text);
	const { lines, start, end } = workspacePackages(text);
	const out = [...lines.slice(0, start + 1), ...packages.map(name => `  - ${name}`), ...lines.slice(end)];
	let result = join(out, eol);
	result = result.replace(/^nodeLinker: .*$/m, `nodeLinker: ${linker}`);
	result = result.replace(/^pnpmfile: .*\r?\n/m, '');
	if (root !== '') {
		result = rewriteKeytar(result, root);
		result = result.replace(/^ {2}foundry-local-sdk: .*$/m, `  foundry-local-sdk: ${path.posix.relative(root, 'build/npm/patches/foundry-local-sdk.patch')}`);
	}
	return result;
}

/** Whether the projects of the derived root use the patched package. */
function usesPatchedPackage(selected) {
	for (const [oldKey] of selected) {
		if (importers.get(oldKey).includes('foundry-local-sdk')) { return true; }
	}
	return false;
}

const workspace = read(workspacePath);

// The root workspace keeps the projects that are not extensions.
const rootPackages = workspacePackages(workspace).packages.filter(name => !isExtension(name));
write(workspacePath, workspaceWith(workspace, { packages: rootPackages, linker, root: '', patched: usesPatchedPackage(rootImporters) }));
// The package manager version is locked in the first document, which starts with a separator.
const lockfilePrefix = linesOf(lockfile)[0] === '---' ? `---${lockfileEol}` : '';
write(lockfilePath, `${lockfilePrefix}${pnpmDocument}${lockfileEol}---${lockfileEol}${withImporters(workspaceDocument, rootImporters)}${lockfileEol}`);

// The extensions are installed as their own roots, with their own lockfiles.
for (const [root, selected] of [['extensions', extensionImporters], ['extensions/copilot', copilotImporters]]) {
	const folder = path.join(source, ...root.split('/'));
	const patched = usesPatchedPackage(selected);
	let document = withImporters(workspaceDocument, selected);
	document = withoutKey(document, 'pnpmfileChecksum');
	document = rewriteKeytar(document, root);
	write(path.join(folder, 'pnpm-lock.yaml'), `${document}${lockfileEol}`);
	const members = selected.filter(([, newKey]) => newKey !== '.').map(([, newKey]) => newKey);
	write(path.join(folder, 'pnpm-workspace.yaml'), workspaceWith(workspace, { packages: members, linker, root, patched }));
}

// Upstream's build reads the install roots from `build/npm/dirs.ts`.
const dirs = read(dirsPath);
const workspaceMembersBlock = /export const workspaceMembers = \[[\s\S]*?\];/.exec(dirs)[0];
const newWorkspaceMembers = workspaceMembersBlock
	.split('\n')
	.filter(line => !/^\t'extensions/.test(line))
	.join('\n');
let newDirs = dirs.replace(workspaceMembersBlock, newWorkspaceMembers);
newDirs = newDirs.replace(
	/\texport const separateRoots = \[[\s\S]*?\];/,
	match => match.replace(/\t'remote',/, "\t'remote',\n\t'extensions',\n\t'extensions/copilot',")
);
newDirs = newDirs.replace(
	/\t'remote': \['remote\/web'\],/,
	`\t'remote': ['remote/web'],\n\t'extensions': [${extensionImporters.filter(([, key]) => key !== '.').map(([key]) => `'${key}'`).join(', ')}],\n\t'extensions/copilot': [${copilotImporters.map(([key]) => `'${key}'`).join(', ')}],`
);
write(dirsPath, newDirs);

// Native version stamping needs signtool and rcedit, and also sees non-Windows prebuilds.
// It is metadata-only, so our unsigned OSS package opts out without changing upstream's default.
const rehPath = path.join(source, 'build', 'gulpfile.reh.ts');
const reh = read(rehPath);
const patchGate = "\t\t\tif (platform === 'win32') {\n\t\t\t\tpackageTasks.push(patchWin32DependenciesTask(destinationFolderName));";
if (!reh.includes(patchGate)) { fail('the REH win32 patch gate was not found'); }
write(rehPath, reh.replace(patchGate, patchGate.replace("platform === 'win32'", "platform === 'win32' && !process.env.VSCODE_OSS_BUILD")));

console.log(`derived the install roots of ${extensionImporters.length + copilotImporters.length} extension projects (linker: ${linker})`);