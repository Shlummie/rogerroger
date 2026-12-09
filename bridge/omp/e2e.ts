// End-to-end check: a real omp session receives a voice prompt through the bridge.
//
//   bun bridge/omp/e2e.ts --expect "<substring>" -- <command> [args...]
//
// 1. Starts omp 18.x headlessly (`--mode rpc-ui` over stdin/stdout, windowsHide) with this folder's
//    rogerroger-bridge.ts as its only extension (OMP_VOICE_BRIDGE=force, since rpc is not the TUI),
//    `--no-session`, and a process-local `--config` overlay (written to the e2e dev folder) that turns
//    off memory, speech, notifications, collab, update checks and auto-resume. The user's default profile
//    is used only for provider auth; their omp config is never changed.
// 2. Waits for the bridge's session file (<work dir>\omp-sessions\<ompPid>-<port>.json). Both omp and the
//    command get ROGERROGER_SESSIONS_DIR set to that throwaway folder, so the command can only reach
//    this omp and the user's own tray app never sees the test session.
// 3. Runs <command> (for example a `roger` call that sends a prompt), hidden, and waits for it to exit 0.
// 4. Waits for omp to report a user message containing the --expect text, then aborts the turn and
//    shuts omp down. The prompt starts one short model call (anthropic/claude-haiku-4-5, override with
//    ROGER_E2E_MODEL), which is aborted as soon as the message is seen.
// 5. Checks the bridge removed its session file when omp exited by itself (a FAIL if not). Prints PASS
//    or FAIL; exit code 0 or 1.
// Logs: %LOCALAPPDATA%\rogerroger-dev\e2e\logs\<stamp>.log. The session token is never printed.
import * as fs from "node:fs";
import * as path from "node:path";

const OMP = path.join(process.env.USERPROFILE!, ".bun", "bin", "omp.exe");
const BRIDGE = path.join(import.meta.dir, "rogerroger-bridge.ts");
const DEV = path.join(process.env.LOCALAPPDATA!, "rogerroger-dev", "e2e");
const LOG_DIR = path.join(DEV, "logs");
const OVERLAY = path.join(DEV, "e2e-overlay.yml");
const MODEL = process.env.ROGER_E2E_MODEL ?? "anthropic/claude-haiku-4-5";

const SESSION_FILE_MS = 60_000;
const COMMAND_MS = 180_000;
const MESSAGE_MS = 30_000;
const SHUTDOWN_MS = 5_000;

// Overlay settings (overlays are never persisted).
const OVERLAY_YML = `# Written by bridge/omp/e2e.ts; passed as \`omp --config <this file>\`, never persisted.
modelRoles:
  default: ${MODEL}
  smol: ${MODEL}
  tiny: ${MODEL}
  plan: ${MODEL}
  memory: ${MODEL}
defaultThinkingLevel: "off"
autoResume: false
startup:
  quiet: true
  showSplash: false
  setupWizard: false
  checkUpdate: false
  changelogMode: hidden
memory:
  backend: "off"
autolearn:
  enabled: false
recap:
  enabled: false
advisor:
  enabled: false
stt:
  enabled: false
speech:
  enabled: false
completion:
  notify: "off"
error:
  notify: "off"
ask:
  notify: "off"
  timeout: 0
collab:
  autoStart: false
spelling:
  autocomplete: "off"
  typoDetection: false
power:
  sleepPrevention: "off"
compaction:
  enabled: false
tools:
  approvalMode: yolo
`;

class Fail extends Error {}

function parseArgs(argv: string[]): { expect: string; command: string[] } {
	const sep = argv.indexOf("--");
	const opts = sep >= 0 ? argv.slice(0, sep) : argv;
	const command = sep >= 0 ? argv.slice(sep + 1) : [];
	const i = opts.indexOf("--expect");
	const expect = i >= 0 ? opts[i + 1] : undefined;
	if (!expect || command.length === 0) {
		console.error('usage: bun bridge/omp/e2e.ts --expect "<substring>" -- <command> [args...]');
		process.exit(2);
	}
	return { expect, command };
}

/** The parent's environment minus anything tying omp to the user's Tern pane or omp session. */
function childEnv(): Record<string, string> {
	const env: Record<string, string> = {};
	for (const [k, v] of Object.entries(process.env)) {
		if (v === undefined) continue;
		if (/^TERN_/i.test(k)) continue;
		if (/^PI_SESSION_|^OMPCODE$|^__PI_|^OMP_PROFILE$|^PI_PROFILE$/i.test(k)) continue;
		if (/^(TERM_PROGRAM|TERM_PROGRAM_VERSION|WT_SESSION|WT_PROFILE_ID)$/i.test(k)) continue;
		env[k] = v;
	}
	env.PI_NOTIFICATIONS = "off";
	env.PI_NO_PTY = "1";
	env.TERM = "xterm-256color";
	env.COLORTERM = "truecolor";
	env.OMP_VOICE_BRIDGE = "force";
	env.ROGERROGER_SESSIONS_DIR = SESSIONS_DIR;
	return env;
}

/** Text of a message's content, which is a string or an array of parts. */
function messageText(content: unknown): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content.map(p => (p && typeof p === "object" && typeof p.text === "string" ? p.text : "")).join("");
}

/** Polls `check` every 250 ms until it returns a value, `abandon` returns a reason, or `ms` passes. */
async function waitFor<T>(what: string, ms: number, check: () => T | undefined, abandon?: () => string | undefined): Promise<T> {
	const end = Date.now() + ms;
	for (;;) {
		const v = check();
		if (v !== undefined) return v;
		const why = abandon?.();
		if (why) throw new Fail(`${what}: ${why}`);
		if (Date.now() >= end) throw new Fail(`timed out after ${ms / 1000} s waiting for ${what}`);
		await Bun.sleep(250);
	}
}

const { expect, command } = parseArgs(process.argv.slice(2));
const stamp = new Date().toISOString().replace(/[:.]/g, "-");
const workDir = path.join(DEV, "work", stamp);
const SESSIONS_DIR = path.join(workDir, "omp-sessions");
for (const d of [LOG_DIR, workDir]) fs.mkdirSync(d, { recursive: true });
fs.writeFileSync(OVERLAY, OVERLAY_YML);
const logPath = path.join(LOG_DIR, `${stamp}.log`);
const logFd = fs.openSync(logPath, "w");
const log = (line: string) => fs.writeSync(logFd, `${new Date().toISOString()} ${line}\n`);
const say = (line: string) => {
	console.log(line);
	log(`## ${line}`);
};

const ompArgs = [
	"--mode",
	"rpc-ui",
	"--no-session",
	"--no-extensions",
	"-e",
	BRIDGE,
	"--config",
	OVERLAY,
	"--model",
	MODEL,
	"--thinking",
	"off",
	"--no-skills",
	"--no-rules",
	"--no-context-files",
	"--no-lsp",
	"--no-title",
	"--no-pty",
];
log(`omp ${ompArgs.join(" ")}`);
log(`cwd ${workDir}`);

type OmpProcess = Bun.Subprocess<"pipe", "pipe", "pipe">;
let omp: OmpProcess | undefined;
let ompExit: number | undefined;
let ompKilled = false;
let sessionFile: string | undefined;
let seenUserMessage = false;
let result: { pass: boolean; reason: string } = { pass: false, reason: "not run" };

function spawnOmp(): OmpProcess {
	return Bun.spawn([OMP, ...ompArgs], {
		cwd: workDir,
		env: childEnv(),
		stdin: "pipe",
		stdout: "pipe",
		stderr: "pipe",
		windowsHide: true,
	});
}

function send(frame: Record<string, unknown>): void {
	if (!omp || ompExit !== undefined) return;
	const line = `${JSON.stringify(frame)}\n`;
	log(`>> ${line.trimEnd()}`);
	try {
		omp.stdin.write(line);
		omp.stdin.flush();
	} catch (err) {
		log(`!! stdin write failed: ${err}`);
	}
}

try {
	omp = spawnOmp();
	const proc = omp;
	say(`omp started (pid ${proc.pid}, model ${MODEL})`);
	proc.exited.then(code => {
		ompExit = code;
		log(`## omp exited ${code}`);
	});

	// stderr drained from the start: a full pipe would block omp.
	void (async () => {
		const dec = new TextDecoder();
		for await (const chunk of proc.stderr) {
			const text = dec.decode(chunk, { stream: true });
			if (text) log(`[omp stderr] ${text.trimEnd()}`);
		}
	})();

	void (async () => {
		const dec = new TextDecoder();
		let buf = "";
		for await (const chunk of proc.stdout) {
			buf += dec.decode(chunk, { stream: true }); // a UTF-8 character may straddle two chunks
			let i: number;
			while ((i = buf.indexOf("\n")) >= 0) {
				const line = buf.slice(0, i);
				buf = buf.slice(i + 1);
				log(`<< ${line.length > 2000 ? `${line.slice(0, 2000)}…` : line}`);
				let f: { type?: string; message?: { role?: string; content?: unknown } };
				try {
					f = JSON.parse(line);
				} catch {
					continue;
				}
				if (
					(f.type === "message_start" || f.type === "message_end") &&
					f.message?.role === "user" &&
					messageText(f.message.content).includes(expect)
				)
					seenUserMessage = true;
			}
		}
	})();

	const ompGone = () => (ompExit !== undefined ? `omp exited early with code ${ompExit}` : undefined);

	// 2. The bridge's session file for this omp process.
	const prefix = `${proc.pid}-`;
	sessionFile = await waitFor(
		"the bridge session file",
		SESSION_FILE_MS,
		() => {
			let names: string[] = [];
			try {
				names = fs.readdirSync(SESSIONS_DIR);
			} catch {}
			const name = names.find(n => n.startsWith(prefix) && n.endsWith(".json"));
			return name ? path.join(SESSIONS_DIR, name) : undefined;
		},
		ompGone,
	);
	const info = JSON.parse(fs.readFileSync(sessionFile, "utf8")) as { port?: number; folder?: string; protocol?: number };
	say(`session file ${path.basename(sessionFile)}: port ${info.port}, folder ${info.folder}, protocol ${info.protocol}`);

	// 3. The command under test.
	say(`running: ${command.join(" ")}`);
	const cmd = Bun.spawn(command, {
		env: { ...process.env, ROGERROGER_SESSIONS_DIR: SESSIONS_DIR },
		stdin: "ignore",
		stdout: "pipe",
		stderr: "pipe",
		windowsHide: true,
	});
	const cmdOut = new Response(cmd.stdout).text();
	const cmdErr = new Response(cmd.stderr).text();
	let cmdExit: number | undefined;
	cmd.exited.then(code => {
		cmdExit = code;
	});
	try {
		await waitFor("the command to exit", COMMAND_MS, () => cmdExit);
	} finally {
		if (cmdExit === undefined) cmd.kill();
	}
	const out = (await cmdOut).trimEnd();
	const err = (await cmdErr).trimEnd();
	if (out) say(`[command stdout]\n${out}`);
	if (err) say(`[command stderr]\n${err}`);
	say(`command exited ${cmdExit}`);
	if (cmdExit !== 0) throw new Fail(`command exited with code ${cmdExit}`);

	// 4. omp saw the prompt.
	await waitFor(`a user message containing ${JSON.stringify(expect)}`, MESSAGE_MS, () => (seenUserMessage ? true : undefined), ompGone);
	say("omp received the prompt as a user message");
	result = { pass: true, reason: "the prompt reached the omp session" };

	send({ id: "abort", type: "abort" });
	await Bun.sleep(500);
} catch (e) {
	result = { pass: false, reason: e instanceof Fail ? e.message : `error: ${e instanceof Error ? (e.stack ?? e.message) : String(e)}` };
} finally {
	// Shut omp down: close stdin, kill after 5 s.
	if (omp) {
		if (ompExit === undefined) {
			try {
				omp.stdin.end();
			} catch {}
			const exited = await Promise.race([omp.exited.then(() => true), Bun.sleep(SHUTDOWN_MS).then(() => false)]);
			if (!exited) {
				log("## omp still running after stdin closed; killing");
				ompKilled = true;
				omp.kill();
				await Promise.race([omp.exited, Bun.sleep(SHUTDOWN_MS)]);
			}
		}
		say(`omp exit code ${ompExit ?? "unknown"}`);
	}
	// 5. The bridge must remove its session file when omp exits by itself (a kill skips its exit handler).
	if (sessionFile && fs.existsSync(sessionFile)) {
		const name = path.basename(sessionFile);
		if (ompKilled) say(`warning: omp was killed, so session file ${name} was left behind; deleting it`);
		else {
			say(`the bridge left its session file ${name} behind after omp exited; deleting it`);
			if (result.pass) result = { pass: false, reason: `the bridge left its session file ${name} behind after omp exited` };
		}
		fs.rmSync(sessionFile, { force: true });
	}
	if (sessionFile) fs.rmSync(`${sessionFile}.tmp`, { force: true });
	try {
		fs.rmSync(workDir, { recursive: true, force: true });
	} catch {}
	say(`${result.pass ? "PASS" : "FAIL"}: ${result.reason}`);
	say(`log ${logPath}`);
}
process.exit(result.pass ? 0 : 1);
