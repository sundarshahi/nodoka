// Checks the preload inside real Node processes. Run: node preload/test.cjs
const { execFileSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const preload = path.join(__dirname, 'preload.cjs');
const home = fs.mkdtempSync(path.join(os.tmpdir(), 'nodoka-preload-'));
// measured outside nodoka: this test may itself run under an installed nodoka on a busy machine
const real = Number(
  execFileSync(process.execPath, ['-p', "require('os').availableParallelism()"], { env: { ...process.env, NODE_OPTIONS: '' } }),
);
const count = (env, esm) =>
  Number(
    execFileSync(
      process.execPath,
      esm
        ? ['--input-type=module', '-e', "import { availableParallelism } from 'node:os'; console.log(availableParallelism())"]
        : ['-p', "require('os').availableParallelism()"],
      { env: { ...process.env, NODOKA_HOME: home, NODE_OPTIONS: `--require="${preload}" --max-semi-space-size=16`, ...env } },
    ),
  );
const check = (what, got, want) => {
  console.log(`${got === want ? 'ok  ' : 'FAIL'} ${what}: ${got}${got === want ? '' : `, expected ${want}`}`);
  if (got !== want) process.exitCode = 1;
};

check('NODOKA_CPUS caps the core count', count({ NODOKA_CPUS: '1' }), 1);
check('… for ESM named imports too (Vitest)', count({ NODOKA_CPUS: '1' }, true), 1);
fs.writeFileSync(path.join(home, 'pressure'), '2');
check('memory pressure → 2 workers', count({ NODOKA_CPUS: '3' }), Math.min(2, real));
const argv = (script, args) => {
  const f = path.join(home, script);
  fs.mkdirSync(path.dirname(f), { recursive: true });
  fs.writeFileSync(f, 'console.log(process.argv.slice(2).join(" "))');
  return execFileSync(process.execPath, [f, ...args], {
    env: { ...process.env, NODOKA_HOME: home, NODE_OPTIONS: `--require="${preload}"`, NODOKA_CPUS: '3' },
  }).toString().trim();
};
check('… and an explicit Jest worker count', argv('node_modules/jest/bin/jest.js', ['--maxWorkers=4', '-w', '6', '--ci']), '--maxWorkers=2 -w 2 --ci');
check('… and Vitest\'s', argv('node_modules/.bin/vitest', ['run', '--maxWorkers', '8', '--max-workers=1']), 'run --maxWorkers 2 --max-workers=1');
check('… never another tool\'s flags', argv('build.js', ['--maxWorkers=4', '-w', '6']), '--maxWorkers=4 -w 6');
const old = new Date(Date.now() - 60_000);
fs.utimesSync(path.join(home, 'pressure'), old, old);
check('a stale pressure file (helper stopped) is ignored', count({ NODOKA_CPUS: '3' }), Math.min(3, real));
check('… and leaves worker counts alone', argv('node_modules/jest/bin/jest.js', ['--maxWorkers=4']), '--maxWorkers=4');
fs.writeFileSync(path.join(home, 'off'), '');
check('`nodoka off` leaves Node alone', count({ NODOKA_CPUS: '1' }), real);
fs.rmSync(home, { recursive: true });

// The test-run gate (preload.cjs for Node, gate.rb for Ruby): a test run an agent starts waits while
// the helper says memory is short, until the helper deletes gate/<pid>; nothing else ever waits.
const { spawn } = require('child_process');
const gateRb = path.join(__dirname, 'gate.rb');
const g = fs.mkdtempSync(path.join(os.tmpdir(), 'nodoka-gate-'));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, ms) => {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(50)) if (f()) return true;
  return false;
};
const fake = (rel) => {
  const f = path.join(g, rel);
  fs.mkdirSync(path.dirname(f), { recursive: true });
  fs.writeFileSync(f, '');
  return f;
};
const start = (cmd, args) => {
  const env = { ...process.env, NODOKA_HOME: g, NODE_OPTIONS: `--require="${preload}"`, RUBYOPT: `-r${gateRb}` };
  delete env.NODOKA_GATED;
  delete env.NODOKA_OFF;
  const child = spawn(cmd, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
  return { child, done: new Promise((r) => child.on('exit', r)) };
};
const pressure = (level, age = 0) => {
  const p = path.join(g, 'pressure');
  fs.writeFileSync(p, String(level));
  const t = new Date(Date.now() - age);
  fs.utimesSync(p, t, t);
};
const waits = async (what, cmd, args) => {
  const r = start(cmd, args);
  const f = path.join(g, 'gate', String(r.child.pid));
  const held = (await until(() => fs.existsSync(f), 10000)) && (await sleep(700), r.child.exitCode === null);
  try { fs.unlinkSync(f); } catch (e) {}
  const gone = await Promise.race([r.done.then(() => true), sleep(3000).then(() => false)]);
  if (!gone) r.child.kill();
  check(what, held && gone, true);
};
const goes = async (what, cmd, args) => {
  const r = start(cmd, args);
  const gone = await Promise.race([r.done.then(() => true), sleep(10000).then(() => false)]);
  if (!gone) r.child.kill();
  check(what, gone && !fs.existsSync(path.join(g, 'gate', String(r.child.pid))), true);
};

(async () => {
  const node = process.execPath;
  const vitest = fake('node_modules/.bin/vitest'), jest = fake('node_modules/jest/bin/jest.js');
  pressure(4);
  await waits('memory short: a Vitest run waits at the gate until the helper lets it go', node, [vitest, 'run']);
  await waits('… and a Jest run', node, [jest, '--ci']);
  await goes('… never a watcher', node, [vitest, 'watch']);
  await goes('… never another tool', node, [fake('build.js')]);
  await goes('… never one of its workers', node, [fake('node_modules/vitest/dist/workers/forks.js')]);
  const r = start(node, [vitest, 'run']);
  await until(() => fs.existsSync(path.join(g, 'gate', String(r.child.pid))), 10000);
  pressure(4, 60_000);
  check('the helper stopped: a waiting run goes', await Promise.race([r.done.then(() => true), sleep(3000).then(() => false)]), true);
  r.child.kill();
  await goes('a stale pressure file: no wait', node, [vitest, 'run']);
  pressure(2);
  await goes('memory at warn: no wait', node, [vitest, 'run']);

  const ruby = require('child_process').spawnSync('ruby', ['-v']).status === 0;
  if (!ruby) return console.log('skip Ruby gate: no ruby here');
  const rspec = fake('bin/rspec'), rails = fake('bin/rails'), bundle = fake('bin/bundle');
  pressure(4);
  await waits('memory short: an rspec run waits at the gate', 'ruby', [rspec, 'spec/models']);
  await waits('… and `rails test`', 'ruby', [rails, 'test', 'test/models']);
  await waits('… and `bundle exec rspec`', 'ruby', [bundle, 'exec', 'rspec']);
  await goes('… never `rails server`', 'ruby', [rails, 'server']);
  await goes('… never another Ruby program', 'ruby', [fake('bin/rubocop')]);
  pressure(2);
  await goes('memory at warn: no wait', 'ruby', [rspec]);
})()
  .catch((e) => { console.log('FAIL', e); process.exitCode = 1; })
  .finally(() => fs.rmSync(g, { recursive: true, force: true }));
