// What the demo's app holds, in place of the prototype's js/data.js: three
// invented projects and their agents.
const PROFILES = {
  work: { label: 'Personal', color: '#7aa2f7', roots: ['~/code'], agy: true, env: { CLAUDE_CONFIG_DIR: '~/.claude' } },
};

const PROJECTS = [
  { id: 'trail', profile: 'work', name: 'trail-tiles', path: '~/code/trail-tiles', icon: 'trail-tiles' },
  { id: 'yard', profile: 'work', name: 'yard-portal', path: '~/code/yard-portal', icon: 'yard-portal' },
  { id: 'buoy', profile: 'work', name: 'buoy-fw', path: '~/code/buoy-fw', icon: 'buoy-fw' },
];

const pull = (n, title, headBranch, checks = 'pass') => ({
  n, state: 'open', checks, title, base: 'main', headBranch, updatedAgo: '12m',
  checkCounts: { fail: 0, running: 0, pass: 3 }, checkRuns: [], review: null, mergeable: true,
});

const WORKTREES = [
  { id: 't-main', project: 'trail', name: 'main', main: true },
  { id: 't-huts', project: 'trail', name: 'feature/winter-huts', base: 'main', diff: [27, 2],
    pr: pull(41, 'Filter the huts to those open in winter', 'feature/winter-huts') },
  { id: 'y-main', project: 'yard', name: 'main', main: true },
  { id: 'y-pass', project: 'yard', name: 'feature/passkey-login', base: 'main', diff: [142, 6],
    pr: pull(214, 'Sign in with a passkey', 'feature/passkey-login') },
  { id: 'y-round', project: 'yard', name: 'fix/invoice-rounding', base: 'main', diff: [89, 2],
    pr: pull(219, 'Round invoice totals to whole cents', 'fix/invoice-rounding') },
  { id: 'f-main', project: 'buoy', name: 'main', main: true },
  { id: 'f-packets', project: 'buoy', name: 'feature/compact-packets', base: 'main',
    pr: pull(88, 'Pack readings into one LoRa frame', 'feature/compact-packets') },
  { id: 'f-gps', project: 'buoy', name: 'fix/gps-noise', base: 'main', diff: [28, 4],
    pr: pull(91, 'Skip noisy GPS sentences', 'fix/gps-noise') },
  { id: 'f-sum', project: 'buoy', name: 'gps-checksum', base: 'fix/gps-noise', diff: [12, 0] },
  { id: 'f-tests', project: 'buoy', name: 'gps-tests', base: 'fix/gps-noise', diff: [35, 0] },
];

const T = { rounding: [] };
const PROJECT_ROOTS = [];
const RELEASE_NOTES = { current: '0.1.14' };
const SAMPLE_FILES = {};
const BUILDLOG = '';
const generic = (title, summary) => [{ user: title }, { md: summary }];
const longChat = () => [];

const GPS_REPLY = `Found it. Noise on the serial line flips a byte, \`from_utf8\` fails, and the \`unwrap\` restarts the board. A sentence that can't be read is now skipped:

\`\`\`rust
pub fn parse(line: &[u8]) -> Option<Fix> {
    let text = core::str::from_utf8(line).ok()?;
    let mut fields = text.strip_prefix("$GPGGA,")?.split(',').skip(1);
    let lat = degrees(fields.next()?, fields.next()?)?;
    let lon = degrees(fields.next()?, fields.next()?)?;
    Some(Fix { lat, lon })
}
\`\`\`

The receiver sends another within a second, so nothing is lost. All 16 tests pass.`;

let SESSIONS = [
  { id: 'trail1', wt: 't-main', harness: 'codex', model: 'gpt-6-astra', title: 'Find and fix the gaps at tile edges', state: 'idle', done: true, ago: 240,
    msgs: generic('Find and fix the gaps at tile edges.', 'Tiles are now drawn with a small margin, so paths meet at the edges.') },
  { id: 'huts', wt: 't-huts', harness: 'claude', model: 'opus', title: 'Let hikers filter the huts by winter', state: 'running', ago: 0, ctx: 41000, msgs: [
    { user: 'Let hikers filter the huts to the ones that stay open in winter, and try it out on the phone.' },
    { md: `Every hut already knows whether it stays open, so the list only needs a chip and a filter:

\`\`\`swift
var shown: [Hut] {
  huts.filter { !winterOnly || $0.isOpenInWinter }
}

Chip("Open in winter", symbol: "snowflake", isOn: $winterOnly)
\`\`\`

Huts that stay open also get a snowflake badge.` },
    { tool: 'Bash', arg: 'chasm device launch club.trailtiles.huts', exit: 0, ms: 14000, out: 'Launched club.trailtiles.huts (pid 61649).' },
    { md: "The chip sits right under the header. Now I'll use it like a hiker would." },
  ], steps: [{ tool: 'Bash', arg: 'chasm device tap "Open in winter"', ms: 600000, out: '' }] },
  { id: 'limits', wt: 'y-main', harness: 'claude', model: 'opus', title: 'Limit the public API per key', state: 'idle', done: true, ago: 130,
    msgs: generic('Limit the public API per key.', 'Rate limiting is now per API key, with a token bucket.') },
  { id: 'passkey', wt: 'y-pass', harness: 'claude', model: 'opus', title: 'Finish passkey sign-in', state: 'running', ago: 0, ctx: 62000, msgs: [
    { user: 'Finish passkey sign-in on this branch and get CI green again.' },
    { tool: 'Read', arg: 'src/auth/passkey.ts', res: '2 lines', out: '…' },
    { tool: 'Bash', arg: 'gh pr checks 214', exit: 1, ms: 1200, out: 'build  pass  1m12s\nunit   pass  48s\ne2e    fail  3m05s\nlint   pass  21s' },
    { md: `The password form stays as it is. A **Sign in with a passkey** button goes above it:

1. \`POST /api/passkey/options\` returns a challenge bound to the session
2. The browser asks the authenticator with \`navigator.credentials.get()\`
3. \`POST /api/passkey/verify\` checks the answer against the stored public key

CI fails because \`e2e/sign-in.spec.ts\` finds the password field by its placeholder, which is now a label. I'll switch the selector to the field's role and name.` },
    { todo: [['Read the failing e2e check', 'done'], ['Verify the answer on the server', 'done'], ['Fix the sign-in selector', 'now'], ['Run the e2e tests', 'todo']] },
  ], steps: [{ tool: 'Bash', arg: 'npx playwright test e2e/sign-in.spec.ts', ms: 600000, out: '' }] },
  { id: 'round', wt: 'y-round', harness: 'codex', model: 'gpt-6-astra', title: 'Invoice totals are off by a cent', state: 'idle', done: true, ago: 5,
    msgs: generic('Invoice totals are off by a cent.', 'Each line is rounded to whole cents, and so is the total.') },
  { id: 'sleep', wt: 'f-main', harness: 'pi', model: 'gpt-5.2', title: 'Measure the sleep current', state: 'idle', done: true, ago: 56,
    msgs: generic('Measure the sleep current on the bench rig.', 'The chip wakes 31 times a second. 29 of those come from `uart0`.') },
  { id: 'packets', wt: 'f-packets', harness: 'agy', model: 'gemini-4-neon-high', title: 'Pack each reading into one frame', state: 'approval', ago: 10, msgs: [
    { user: 'Pack each reading into a single LoRa frame.' },
    { ask: 'How precise should the wave height be?', opts: [{ l: 'Centimetres', d: 'Two bytes.' }, { l: 'Millimetres', d: 'Three bytes.' }] },
  ] },
  { id: 'gps', wt: 'f-gps', harness: 'claude', model: 'opus', title: 'Noise on the GPS line restarts the buoy', state: 'running', ago: 0, ctx: 38000, msgs: [
    { user: 'The buoy off Skarn Point restarted 29 times during the storm. Why?' },
    { tool: 'Bash', arg: 'just logs skarn --since friday', exit: 0, ms: 2100, out: '29 panics, all in gps::parse' },
    { md: 'Every restart is a panic in `gps::parse`, right after a garbled sentence from the receiver. Rain on the connector adds noise to the serial line, and the parser expects clean text:\n\n- **When:** only in heavy rain, up to 6 times an hour\n- **Cost:** about 40 seconds of readings each time' },
    { user: 'Noise on the GPS line makes the buoy panic and restart. Fix it and add a test.' },
    { tool: 'Grep', arg: 'from_utf8', res: '1 match', out: 'src/gps.rs:8:    let text = core::str::from_utf8(line).unwrap();' },
    { tool: 'Edit', arg: 'src/gps.rs', res: '+3 −1', out: '@@ -7,3 +7,5 @@\n+/// The position in a GGA sentence. Line noise gives `None`:\n+/// the receiver sends another within a second.\n pub fn parse(line: &[u8]) -> Option<Fix> {\n-    let text = core::str::from_utf8(line).unwrap();\n+    let text = core::str::from_utf8(line).ok()?;' },
    { md: 'Handed the checksum to `gps-checksum` and the regression suite to `gps-tests`.' },
  ], steps: [{ tool: 'Bash', arg: 'cargo test', ms: 1300, exit: 0, out: 'running 16 tests\n................\ntest result: ok. 16 passed; 0 failed' }], pending: GPS_REPLY },
  { id: 'checksum', parent: 'gps', wt: 'f-sum', harness: 'claude', model: 'sonnet', title: 'Check the NMEA checksum', state: 'running', ago: 0,
    msgs: [{ user: 'Check the NMEA checksum before parsing.' }], steps: [{ tool: 'Bash', arg: 'cargo test checksum', ms: 600000, out: '' }] },
  { id: 'tests', parent: 'gps', wt: 'f-tests', harness: 'claude', model: 'sonnet', title: 'Cover noisy sentences', state: 'idle', done: true, ago: 1,
    msgs: generic('Cover noisy sentences.', 'Three cases, all passing.') },
];
// The prototype's scripts add to sessions and worktrees of its own data as they
// load. A stand-in takes what isn't here, until play.js puts `find` back.
for (const list of [SESSIONS, WORKTREES, PROJECTS])
  list.find = (test) => Array.prototype.find.call(list, test) ?? { msgs: [], steps: [], queue: [] };
const OURS = { sessions: SESSIONS.map((s) => s.id), worktrees: WORKTREES.map((w) => w.id) };

const DIFF = [
  { p: 'src/gps.rs', st: 'M', patch: `@@ -4,10 +4,12 @@
     pub lon: f32,
 }

+/// The position in a GGA sentence. Line noise gives \`None\`:
+/// the receiver sends another within a second.
 pub fn parse(line: &[u8]) -> Option<Fix> {
-    let text = core::str::from_utf8(line).unwrap();
+    let text = core::str::from_utf8(line).ok()?;
     let mut fields = text.strip_prefix("$GPGGA,")?.split(',').skip(1);
     let lat = degrees(fields.next()?, fields.next()?)?;
     let lon = degrees(fields.next()?, fields.next()?)?;` },
  { p: 'src/main.rs', st: 'M', patch: `@@ -9,9 +9,10 @@
     let mut board = Board::init();
     loop {
         let line = board.gps.read_line().await;
-        if let Some(fix) = gps::parse(&line) {
-            board.radio.send(&fix).await;
-        }
+        match gps::parse(&line) {
+            Some(fix) => board.radio.send(&fix).await,
+            None => defmt::debug!("skipped"),
+        }
     }
 }` },
  { p: 'tests/gps_noise.rs', st: 'A', patch: `@@ -0,0 +1,21 @@
+use buoy_fw::gps::parse;
+
+#[test]
+fn skips_a_sentence_with_line_noise() {
+    let noisy = b"$GPGGA,092751,53\\xff1.68";
+    assert!(parse(noisy).is_none());
+}
+
+#[test]
+fn reads_the_sentence_after_it() {
+    let clean = b"$GPGGA,092752,5321.68,N,00630.34,W";
+    let fix = parse(clean).unwrap();
+    assert!((fix.lat - 53.3613).abs() < 0.001);
+    assert!((fix.lon + 6.5057).abs() < 0.001);
+}
+
+#[test]
+fn a_receiver_without_a_fix_gives_none() {
+    let empty = b"$GPGGA,101500,,,,,0,0";
+    assert!(parse(empty).is_none());
+}` },
];
