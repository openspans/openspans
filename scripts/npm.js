#!/usr/bin/env node
// The npm package's command: runs this platform's binary (scripts/packages.py).
const { spawn } = require('node:child_process');
const { join } = require('node:path');

const bin = join(__dirname, 'bin', `${process.platform}-${process.arch}`, 'openspans');
const child = spawn(bin, process.argv.slice(2), { stdio: 'inherit' });
child.on('error', (e) => {
  console.error(`openspans: ${e.message}`);
  process.exitCode = 1;
});
child.on('exit', (code, signal) => {
  process.exitCode = code ?? (signal ? 1 : 0);
});
// in a terminal Ctrl-C reaches the binary too, and a second one skips its drain: do not pass it on
process.on('SIGINT', () => process.stdin.isTTY || child.kill('SIGINT'));
for (const signal of ['SIGTERM', 'SIGHUP', 'SIGQUIT']) process.on(signal, () => child.kill(signal));
