// nodoka: loaded into every Node.js and Bun process through NODE_OPTIONS / BUN_OPTIONS.
// Makes os.cpus() and os.availableParallelism() report nodoka's worker cap, so tools that size
// their worker pools from the core count (Next.js, Jest, Vitest, terser, thread-loader, pnpm…)
// start fewer workers. Only counts change, never behaviour. It must never throw.
try {
  (function () {
    var env = process.env;
    if (env.NODOKA_OFF === '1' || (process.versions && process.versions.electron)) return;
    var os = require('os');
    var home = env.NODOKA_HOME || (env.HOME || os.homedir()) + '/.nodoka';
    if (require('fs').existsSync(home + '/off')) return;
    gate(require('fs'), home, env);
    var cpus = os.cpus;
    var real = typeof os.availableParallelism === 'function' ? os.availableParallelism() : cpus.call(os).length;
    var n = parseInt(env.NODOKA_CPUS, 10);
    if (!(n > 0)) n = Math.max(2, Math.floor(real / 2)); // at least 2: tools compute cpus - 1
    // While the machine is short of memory (the helper writes the level every few seconds), every
    // Node tool that starts uses the fewest workers: a real `next build` peaked at ~0.6 GB, not 1.1.
    try {
      var fs = require('fs'), p = home + '/pressure';
      if (Date.now() - fs.statSync(p).mtimeMs < 30000 && parseInt(fs.readFileSync(p, 'utf8'), 10) >= 2) {
        n = Math.min(n, 2);
        // An explicit worker count bypasses the core count: an agent's `jest --maxWorkers=4` held 1.6 GB
        // while a Mac froze. Jest and Vitest only; a percentage already follows the core count.
        var a = process.argv;
        if (/(^|[\\/])(jest|vitest)([\\/.]|$)/.test(a[1] || '')) {
          for (var i = 2; i < a.length; i++) {
            var m = /^(--max-?[wW]orkers=|-w=?)(\d+)$/.exec(a[i]);
            if (m) { if (+m[2] > n) a[i] = m[1] + n; continue; }
            if (/^(--max-?[wW]orkers|-w)$/.test(a[i]) && /^\d+$/.test(a[i + 1] || '') && +a[i + 1] > n) a[i + 1] = String(n);
          }
        }
      }
    } catch (e) {}
    if (n >= real) return;
    os.cpus = function () { return cpus.apply(os, arguments).slice(0, n); };
    os.availableParallelism = function () { return n; };
    try { require('module').syncBuiltinESMExports(); } catch (e) {}
  })();
} catch (e) {}

// A Jest or Vitest run an agent starts waits here while memory is short and enough test runs are
// going, before any test code loads, so no test timer runs while it waits. The helper decides who
// goes: it deletes gate/<pid>. Never longer than 10 minutes, and not at all once the helper stops.
function gate(fs, home, env) {
  var a = process.argv;
  if (env.NODOKA_GATED || !/(^|[\\/])(jest|vitest)(\.[cm]?js)?$/.test(a[1] || '')) return;
  if (/^(watch|dev)$/.test(a[2] || '') || a.some(function (x) { return /^--watch/.test(x); })) return;
  var tty = require('tty');
  if (tty.isatty(0) || tty.isatty(1) || tty.isatty(2)) return; // a terminal's: someone is watching
  env.NODOKA_GATED = '1'; // its workers and what it starts never wait
  var p = home + '/pressure', dir = home + '/gate', f = dir + '/' + process.pid;
  var fresh = function () { try { return Date.now() - fs.statSync(p).mtimeMs < 30000; } catch (e) { return false; } };
  if (!fresh() || parseInt(fs.readFileSync(p, 'utf8'), 10) < 4) return;
  try { fs.mkdirSync(dir); } catch (e) {}
  fs.writeFileSync(f, '');
  try {
    var cell = new Int32Array(new SharedArrayBuffer(4)), end = Date.now() + 600000;
    while (fs.existsSync(f) && fresh() && Date.now() < end) Atomics.wait(cell, 0, 0, 250);
  } finally {
    try { fs.unlinkSync(f); } catch (e) {}
  }
}
