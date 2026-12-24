// Before the tests: the browser and the program. Nothing is downloaded when it is there already.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ui = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const run = (cwd, command, ...args) => execFileSync(command, args, { cwd, stdio: ['ignore', 'inherit', 'inherit'] });
if (!fs.existsSync(path.join(ui, 'node_modules/@playwright/test'))) run(ui, 'npm', 'ci', '--no-audit', '--no-fund');
run(ui, 'npx', 'playwright', 'install', 'chromium');
run(path.dirname(ui), 'cargo', 'build', '--locked', '-q', '-p', 'embed-log-cli', '--bin', 'embed-log');
