// bun test: the protocol v1 handler on a real HTTP server on 127.0.0.1, with a fake session.
// Requests go over a raw TCP socket so the test controls every header (Host, Origin) exactly.
// Open dialogs and SSE clients go through the real Hub; the ask wrapper runs against a fake native ask and a fake of
// omp's form rules.
import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import rogerrogerBridge, {
	type ApproveFn,
	ApprovalGate,
	type AskParams,
	BRIDGE_VERSION,
	CAPABILITIES,
	type CommandInfo,
	commandList,
	clearQueued,
	type ComposerEditor,
	type ComposerState,
	createHandler,
	describeComponent,
	type EditorFactory,
	type FormField,
	type FormKit,
	type FormOption,
	findModel,
	findQueueHost,
	HttpError,
	Hub,
	type InvokeTool,
	jobsOf,
	levelsOf,
	MAX_BODY,
	type ModelInfo,
	type ModelRegistry,
	type ModeRequest,
	type ModeResult,
	modesOf,
	type OmpModel,
	type PlanChoice,
	PROTOCOL,
	type QueueHost,
	type QueueItem,
	type QueueSession,
	readQueue,
	removeQueued,
	runAsk,
	matchLabel,
	openDialog,
	operateScreen,
	readScreen,
	SCREEN_KEYS,
	type ScreenControl,
	type ScreenRequest,
	type ScreenState,
	type ScreenTui,
	type SessionChange,
	type SessionInfo,
	type SessionState,
	type SetModelResult,
	THINKING_LEVELS,
	tierFamily,
	voiceForm,
	watchComposer,
} from "./rogerroger-bridge.ts";

const TOKEN = "0123456789abcdef".repeat(4);
const INFO: SessionInfo = {
	sessionId: "sess-1",
	folder: "rogerroger",
	title: "Voice bridge",
	cwd: "C:\\work\\rogerroger",
	profile: "default",
};

let server: Server;
let port = 0;
let idle = true;
let calls: unknown[][] = [];
let aborts = 0;
let failSend: "throw" | "reject" | null = null;
let hub = new Hub();
let subscribers = 0;
let planCalls: Array<[string, PlanChoice, string | undefined]> = [];
let planResult: boolean | "throw" = true;
let branch: unknown[] = [];
let suggestion: string[] = [];

const HAIKU: ModelInfo = { provider: "anthropic", id: "claude-haiku-4-5", name: "Claude Haiku 4.5" };
const SONNET: ModelInfo = { provider: "anthropic", id: "claude-sonnet-4-6", name: "Claude Sonnet 4.6" };
/** The levels each fake model takes. */
const LEVELS: Record<string, string[]> = {
	"claude-haiku-4-5": ["off", "minimal", "low", "medium", "high", "xhigh"],
	"claude-sonnet-4-6": ["off", "low", "medium", "high"],
};
let current: ModelInfo | null = HAIKU;
let thinking = "off";
/** What setModel and setThinking were called with, in order. */
let modelCalls: string[] = [];
let setResult: SetModelResult | "throw" = "ok";

const SESSION0: SessionState = {
	name: "voice work",
	context: { tokens: 12000, window: 200000, percent: 6 },
	cost: 0.42,
	modes: { plan: "inactive", vibe: "inactive", goal: "inactive", loop: "inactive", objective: null },
	fast: false,
	toolsExpanded: false,
	jobs: [{ id: "bg-1", label: "cargo test", status: "running" }],
	queued: false,
};
let sessionNow: SessionState = SESSION0;
let sessionCalls: SessionChange[] = [];
let sessionRefusal: HttpError | null = null;
let modeCalls: ModeRequest[] = [];
let modeResult: ModeResult | undefined;
let compactCalls: Array<string | undefined> = [];
let compactRefusal: HttpError | null = null;
let btwCalls: string[] = [];
/** The side answer; "hang" never answers (until aborted). */
let btwAnswer: string = "Four.";
let btwSignals: AbortSignal[] = [];
/** The fake input box; null: this session has none. */
let box: ComposerState | null = { text: "", images: 0 };
let sent: string[] = [];
let commandsRun: string[] = [];
/** The fake omp handler never finishes (like /compact); else it finishes a moment later, a /rename renaming. */
let commandHangs = false;
let quits = 0;
let approvalCalls: Array<[string, string]> = [];
let approvalOutcome: true | string = true;
const SCREEN0: ScreenState = { focus: { kind: "editor", text: "", component: "CustomEditor" }, overlays: [] };
let screenNow: ScreenState | HttpError = SCREEN0;
let screenCalls: ScreenRequest[] = [];
let screenRefusal: HttpError | null = null;
const COMMANDS: CommandInfo[] = [
	{ name: "compact", description: "Compact the context", source: "builtin", aliases: [] },
	{ name: "review", description: "Review changes", source: "prompt", aliases: [] },
];
let queueItems: QueueItem[] = [];
let queueCalls: string[] = [];
let queueRefusal: HttpError | null = null;
const noBox = () => new HttpError(422, "this session has no interactive input box");

beforeAll(async () => {
	let handler: ((req: IncomingMessage, res: ServerResponse) => void) | undefined;
	server = createServer((req, res) => handler?.(req, res));
	const { promise, resolve } = Promise.withResolvers<void>();
	server.listen(0, "127.0.0.1", () => resolve());
	await promise;
	const addr = server.address();
	if (!addr || typeof addr === "string") throw new Error("no port");
	port = addr.port;
	handler = createHandler({
		token: TOKEN,
		port,
		sendUserMessage: (...args: unknown[]) => {
			calls.push(args);
			if (failSend === "throw") throw new Error("send exploded");
			if (failSend === "reject") return Promise.reject(new Error("send rejected"));
			return undefined;
		},
		abort: () => {
			aborts++;
		},
		isIdle: () => idle,
		lastActive: () => 1794000000000,
		info: () => INFO,
		branch: () => branch,
		suggestion: () => suggestion,
		pending: () => hub.pending(),
		answerAsk: (callId, answers) => hub.answerAsk(callId, answers),
		answerPlanReview: async (reviewId, choice, feedback) => {
			planCalls.push([reviewId, choice, feedback]);
			if (planResult === "throw") throw new Error("resolvePlanReview exploded");
			return planResult;
		},
		modelState: () => ({ model: current, thinking, levels: current ? LEVELS[current.id] : ["off"] }),
		models: () => [HAIKU, SONNET],
		setModel: async (provider, id) => {
			modelCalls.push(`model ${provider ?? "?"}/${id}`);
			if (setResult === "throw") throw new Error("setModel exploded");
			if (setResult !== "ok") return setResult;
			current = [HAIKU, SONNET].find(m => m.id === id) ?? null;
			thinking = "medium"; // omp applies the new model's default level
			return "ok";
		},
		setThinking: level => {
			modelCalls.push(`thinking ${level}`);
			// omp clamps: the highest level the model takes at or below the one asked for.
			const takes = current ? LEVELS[current.id] : ["off"];
			thinking = takes.filter(l => THINKING_LEVELS.indexOf(l) <= THINKING_LEVELS.indexOf(level)).at(-1) ?? "off";
		},
		subscribe: sink => {
			subscribers++;
			changed();
			const off = hub.subscribe(sink);
			return () => {
				subscribers--;
				changed();
				off();
			};
		},
		keepaliveMs: 100,
		session: () => sessionNow,
		setSession: async change => {
			sessionCalls.push(change);
			if (sessionRefusal) throw sessionRefusal;
			sessionNow = {
				...sessionNow,
				...(change.name !== undefined ? { name: change.name } : {}),
				...(change.toolsExpanded !== undefined ? { toolsExpanded: change.toolsExpanded } : {}),
				...(change.fast !== undefined ? { fast: change.fast } : {}),
			};
		},
		setMode: async request => {
			modeCalls.push(request);
			return modeResult;
		},
		compact: async focus => {
			compactCalls.push(focus);
			if (compactRefusal) throw compactRefusal;
		},
		btw: (text, signal) => {
			btwCalls.push(text);
			btwSignals.push(signal);
			if (btwAnswer !== "hang") return Promise.resolve(btwAnswer);
			const { promise, reject } = Promise.withResolvers<string>();
			signal.addEventListener("abort", () => reject(new Error("aborted")), { once: true });
			return promise;
		},
		btwTimeoutMs: 200,
		composer: () => {
			if (!box) throw noBox();
			return { ...box };
		},
		editComposer: (action, text) => {
			if (!box) throw noBox();
			if (action === "set") box.text = text ?? "";
			if (action === "clear") box.text = "";
			if (action === "append") box.text += text ?? "";
			if (action === "send") {
				if (!box.text.trim()) throw new HttpError(409, "the input box is empty");
				sent.push(box.text);
				box.text = "";
			}
			return box.text;
		},
		runCommand: text => {
			if (!box) throw noBox();
			if (box.text !== "" || box.images > 0) throw new HttpError(409, "the input box isn't empty");
			commandsRun.push(text);
			const { promise, resolve } = Promise.withResolvers<void>();
			if (commandHangs) return promise;
			// omp's handler finishes after the Enter call returns (it awaits input hooks first).
			setImmediate(() => {
				if (text.startsWith("/rename ")) sessionNow = { ...sessionNow, name: text.slice("/rename ".length) };
				resolve();
			});
			return promise;
		},
		commandSettleMs: 200,
		commands: async () => COMMANDS,
		quit: () => {
			quits++;
		},
		answerApproval: (toolCallId, decision) => {
			approvalCalls.push([toolCallId, decision]);
			return approvalOutcome;
		},
		screen: () => {
			if (screenNow instanceof HttpError) throw screenNow;
			return screenNow;
		},
		operateScreen: async request => {
			screenCalls.push(request);
			if (screenRefusal) throw screenRefusal;
			return { focus: { kind: "select", title: "after", items: [{ label: "a", selected: true }], index: 0 }, overlays: [] };
		},
		queue: () => {
			if (queueRefusal) throw queueRefusal;
			return { items: queueItems.map(item => ({ ...item })) };
		},
		removeQueued: (index, text) => {
			if (queueRefusal) throw queueRefusal;
			queueCalls.push(`remove ${index} ${text}`);
			if (queueItems[index]?.text !== text) return "the queue changed";
			queueItems = queueItems.filter((_, i) => i !== index).map((item, i) => ({ ...item, index: i }));
			return true;
		},
		clearQueue: () => {
			if (queueRefusal) throw queueRefusal;
			queueCalls.push("clear");
			queueItems = [];
		},
	});
});

afterAll(() => {
	server.close();
});

beforeEach(() => {
	idle = true;
	calls = [];
	aborts = 0;
	failSend = null;
	hub = new Hub();
	planCalls = [];
	planResult = true;
	branch = [];
	suggestion = [];
	current = HAIKU;
	thinking = "off";
	modelCalls = [];
	setResult = "ok";
	sessionNow = SESSION0;
	sessionCalls = [];
	sessionRefusal = null;
	modeCalls = [];
	modeResult = { ok: true, changed: true, state: { plan: { status: "active", planFilePath: "p.md" }, vibe: { status: "inactive" }, goal: { status: "inactive" }, loop: { status: "inactive" } } } as ModeResult;
	compactCalls = [];
	compactRefusal = null;
	btwCalls = [];
	btwAnswer = "Four.";
	btwSignals = [];
	box = { text: "", images: 0 };
	sent = [];
	commandsRun = [];
	commandHangs = false;
	quits = 0;
	approvalCalls = [];
	approvalOutcome = true;
	screenNow = SCREEN0;
	screenCalls = [];
	screenRefusal = null;
	queueItems = [];
	queueCalls = [];
	queueRefusal = null;
});

type Options = {
	auth?: string | null; // null = no Authorization header
	host?: string;
	origin?: string;
	contentType?: string | null; // null = no Content-Type header
	body?: string;
	port?: number; // default: the test handler's server
};
type Reply = { status: number; body: Record<string, unknown> };

async function call(method: string, path: string, opts: Options = {}): Promise<Reply> {
	const target = opts.port ?? port;
	const lines = [`${method} ${path} HTTP/1.1`, `Host: ${opts.host ?? `127.0.0.1:${target}`}`, "Connection: close"];
	const auth = opts.auth === undefined ? `Bearer ${TOKEN}` : opts.auth;
	if (auth !== null) lines.push(`Authorization: ${auth}`);
	if (opts.origin !== undefined) lines.push(`Origin: ${opts.origin}`);
	const body = opts.body ?? "";
	const contentType = opts.contentType === undefined ? (method === "POST" ? "application/json" : null) : opts.contentType;
	if (contentType !== null) lines.push(`Content-Type: ${contentType}`);
	if (method === "POST") lines.push(`Content-Length: ${Buffer.byteLength(body)}`);
	const raw = `${lines.join("\r\n")}\r\n\r\n${body}`;

	// Done at the end of the stream, or once Content-Length bytes arrived: Bun's server keeps a `Connection: close`
	// socket open when the reply is written later than the request ended (as the engine's client never waits for EOF).
	const { promise, resolve, reject } = Promise.withResolvers<string>();
	const chunks: Buffer[] = [];
	const socket = connect(target, "127.0.0.1", () => socket.write(raw));
	socket.on("data", (c: Buffer) => {
		chunks.push(c);
		const sofar = Buffer.concat(chunks);
		const end = sofar.indexOf("\r\n\r\n");
		const length = end < 0 ? undefined : /\r\ncontent-length:\s*(\d+)/i.exec(sofar.subarray(0, end).toString("latin1"))?.[1];
		if (length !== undefined && sofar.length >= end + 4 + Number(length)) {
			resolve(sofar.toString("utf8"));
			socket.destroy();
		}
	});
	socket.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
	socket.on("error", reject);
	const text = await promise;

	const split = text.indexOf("\r\n\r\n");
	const status = Number(text.slice(0, split).split(" ")[1]);
	return { status, body: JSON.parse(text.slice(split + 4)) };
}

const prompt = (body: unknown, opts: Options = {}) => call("POST", "/v1/prompt", { body: JSON.stringify(body), ...opts });

describe("security", () => {
	test("401 without a token", async () => {
		expect((await call("GET", "/v1/hello", { auth: null })).status).toBe(401);
	});

	test("401 with a wrong token", async () => {
		expect((await call("GET", "/v1/hello", { auth: `Bearer ${"f".repeat(64)}` })).status).toBe(401);
		expect((await call("GET", "/v1/hello", { auth: TOKEN })).status).toBe(401);
		expect((await prompt({ text: "hi" }, { auth: "Bearer x" })).status).toBe(401);
		expect(calls).toEqual([]);
	});

	test("403 with an Origin header, even with the right token", async () => {
		expect((await call("GET", "/v1/hello", { origin: "https://example.com" })).status).toBe(403);
		expect((await call("GET", "/v1/hello", { origin: "null" })).status).toBe(403);
		expect((await prompt({ text: "hi" }, { origin: `http://127.0.0.1:${port}` })).status).toBe(403);
		expect(calls).toEqual([]);
	});

	test("403 with a wrong Host", async () => {
		expect((await call("GET", "/v1/hello", { host: `localhost:${port}` })).status).toBe(403);
		expect((await call("GET", "/v1/hello", { host: "127.0.0.1" })).status).toBe(403);
		expect((await call("GET", "/v1/hello", { host: `127.0.0.1:${port + 1}` })).status).toBe(403);
		expect((await prompt({ text: "hi" }, { host: "evil.example" })).status).toBe(403);
		expect(calls).toEqual([]);
	});

	test("415 for a POST without a JSON content type", async () => {
		expect((await prompt({ text: "hi" }, { contentType: null })).status).toBe(415);
		expect((await prompt({ text: "hi" }, { contentType: "text/plain" })).status).toBe(415);
		expect((await call("POST", "/v1/abort", { contentType: "application/x-www-form-urlencoded", body: "a=1" })).status).toBe(415);
		expect(calls).toEqual([]);
		expect(aborts).toBe(0);
	});

	test("a JSON content type with a charset is accepted", async () => {
		expect((await prompt({ text: "hi" }, { contentType: "application/json; charset=utf-8" })).status).toBe(200);
	});

	test("413 over 64 KiB", async () => {
		const reply = await prompt({ text: "a".repeat(MAX_BODY) });
		expect(reply.status).toBe(413);
		expect(calls).toEqual([]);
	});

	test("a body of exactly 64 KiB is accepted", async () => {
		const overhead = JSON.stringify({ text: "" }).length;
		const reply = await prompt({ text: "a".repeat(MAX_BODY - overhead) });
		expect(reply.status).toBe(200);
		expect(calls).toHaveLength(1);
	});
});

const user = (text: string) => ({ type: "message", message: { role: "user", content: [{ type: "text", text }] } });
const assistant = (...content: unknown[]) => ({ type: "message", message: { role: "assistant", content } });
const toolResult = (text: string) => ({
	type: "message",
	message: { role: "toolResult", toolCallId: "tc-1", toolName: "read", content: [{ type: "text", text }] },
});

describe("GET /v1/last", () => {
	test("same auth rules as every endpoint: 401, 403 Origin, 403 Host, 405 for POST", async () => {
		branch = [assistant({ type: "text", text: "secret" })];
		expect((await call("GET", "/v1/last", { auth: null })).status).toBe(401);
		expect((await call("GET", "/v1/last", { auth: "Bearer nope" })).status).toBe(401);
		expect((await call("GET", "/v1/last", { origin: "https://example.com" })).status).toBe(403);
		expect((await call("GET", "/v1/last", { host: `localhost:${port}` })).status).toBe(403);
		expect((await call("POST", "/v1/last", { body: "{}" })).status).toBe(405);
	});

	test("null when the session has no assistant message", async () => {
		expect(await call("GET", "/v1/last")).toEqual({ status: 200, body: { text: null } });
		branch = [user("hello"), { type: "custom_message", customType: "x", content: "not a reply" }];
		expect(await call("GET", "/v1/last")).toEqual({ status: 200, body: { text: null } });
	});

	test("text parts joined with blank lines; thinking and tool calls left out", async () => {
		branch = [
			user("explain"),
			assistant(
				{ type: "thinking", thinking: "let me think" },
				{ type: "text", text: "First part.\n" },
				{ type: "toolCall", id: "tc-1", name: "read", arguments: { path: "a" } },
				{ type: "text", text: "  " },
				{ type: "text", text: "Second part." },
			),
		];
		expect(await call("GET", "/v1/last")).toEqual({ status: 200, body: { text: "First part.\n\nSecond part." } });
	});

	test("the newest assistant message with text wins; tool results and later text-less messages are skipped", async () => {
		branch = [
			assistant({ type: "text", text: "old answer" }),
			user("again"),
			assistant({ type: "text", text: "new answer" }),
			assistant({ type: "toolCall", id: "tc-1", name: "read", arguments: {} }),
			toolResult("file contents"),
			assistant({ type: "thinking", thinking: "hmm" }),
		];
		expect((await call("GET", "/v1/last")).body).toEqual({ text: "new answer" });
	});
});

describe("GET /v1/suggestion", () => {
	test("idle: the first choice as text, plus every choice", async () => {
		suggestion = ["run the tests", "commit it"];
		expect(await call("GET", "/v1/suggestion")).toEqual({ status: 200, body: { text: "run the tests", choices: ["run the tests", "commit it"] } });
	});

	test("nothing shown, or omp busy: null and no choices", async () => {
		expect((await call("GET", "/v1/suggestion")).body).toEqual({ text: null, choices: [] });
		suggestion = ["run the tests"];
		idle = false;
		expect((await call("GET", "/v1/suggestion")).body).toEqual({ text: null, choices: [] });
	});

	test("405 for POST", async () => {
		expect((await call("POST", "/v1/suggestion", { body: "{}" })).status).toBe(405);
	});
});

describe("/v1/model", () => {
	const set = (body: unknown) => call("POST", "/v1/model", { body: JSON.stringify(body) });

	test("GET: the model, its thinking level and levels, and the usable models", async () => {
		expect(await call("GET", "/v1/model")).toEqual({
			status: 200,
			body: { model: HAIKU, thinking: "off", levels: LEVELS["claude-haiku-4-5"], models: [HAIKU, SONNET] },
		});
		current = null;
		expect((await call("GET", "/v1/model")).body).toEqual({ model: null, thinking: "off", levels: ["off"], models: [HAIKU, SONNET] });
	});

	test("POST a model: switched, and the new state comes back (omp's default level for it)", async () => {
		expect(await set({ provider: "anthropic", id: "claude-sonnet-4-6" })).toEqual({
			status: 200,
			body: { model: SONNET, thinking: "medium", levels: LEVELS["claude-sonnet-4-6"] },
		});
		expect(modelCalls).toEqual(["model anthropic/claude-sonnet-4-6"]);
		// The provider may be left out.
		expect((await set({ id: "claude-haiku-4-5" })).body).toMatchObject({ model: HAIKU });
		expect(modelCalls.at(-1)).toBe("model ?/claude-haiku-4-5");
	});

	test("POST a level: omp clamps it to what the model takes, and the reply says what it became", async () => {
		expect(await set({ thinking: "high" })).toEqual({ status: 200, body: { model: HAIKU, thinking: "high", levels: LEVELS["claude-haiku-4-5"] } });
		current = SONNET;
		expect((await set({ thinking: "max" })).body).toMatchObject({ model: SONNET, thinking: "high" });
		expect((await set({ thinking: "minimal" })).body).toMatchObject({ thinking: "off" });
		expect(modelCalls).toEqual(["thinking high", "thinking max", "thinking minimal"]);
	});

	test("POST both: the model first, then the level", async () => {
		expect((await set({ provider: "anthropic", id: "claude-sonnet-4-6", thinking: "high" })).body).toEqual({
			model: SONNET,
			thinking: "high",
			levels: LEVELS["claude-sonnet-4-6"],
		});
		expect(modelCalls).toEqual(["model anthropic/claude-sonnet-4-6", "thinking high"]);
	});

	test("an unknown model or one several providers offer is 400, one without an API key 422; nothing else changes", async () => {
		setResult = "unknown";
		expect(await set({ provider: "anthropic", id: "claude-nope", thinking: "high" })).toEqual({
			status: 400,
			body: { error: "omp has no model anthropic/claude-nope" },
		});
		setResult = "ambiguous";
		expect(await set({ id: "gpt-6" })).toEqual({ status: 400, body: { error: "several providers offer gpt-6; give a provider" } });
		setResult = "no-key";
		expect(await set({ provider: "openai", id: "gpt-6" })).toEqual({ status: 422, body: { error: "no API key for openai/gpt-6" } });
		expect(modelCalls).toEqual(["model anthropic/claude-nope", "model ?/gpt-6", "model openai/gpt-6"]);
		expect(thinking).toBe("off");
		setResult = "throw";
		expect(await set({ id: "x" })).toEqual({ status: 500, body: { error: "setModel exploded" } });
	});

	test("400 for a bad body; nothing is called", async () => {
		const bad: Array<[unknown, string]> = [
			[{}, "give a model id, a thinking level or both"],
			[[], "body must be a JSON object"],
			[{ provider: "anthropic" }, "provider needs an id"],
			[{ provider: "", id: "x" }, "provider must be a non-empty string"],
			[{ id: 5 }, "id must be a non-empty string"],
			[{ thinking: "extra high" }, "thinking must be one of off, minimal, low, medium, high, xhigh, max"],
			[{ thinking: null }, "thinking must be one of off, minimal, low, medium, high, xhigh, max"],
		];
		for (const [body, error] of bad) expect(await set(body)).toEqual({ status: 400, body: { error } });
		expect(modelCalls).toEqual([]);
	});

	test("auth and method rules apply", async () => {
		expect((await call("GET", "/v1/model", { auth: null })).status).toBe(401);
		expect((await call("GET", "/v1/model", { origin: "https://example.com" })).status).toBe(403);
		expect((await call("POST", "/v1/model", { body: JSON.stringify({ thinking: "high" }), contentType: "text/plain" })).status).toBe(415);
		expect((await call("DELETE", "/v1/model")).status).toBe(405);
		expect(modelCalls).toEqual([]);
	});
});

describe("model helpers", () => {
	const model = (provider: string, id: string, efforts?: string[]): OmpModel => ({ provider, id, name: id, reasoning: efforts !== undefined, thinking: efforts && { efforts } });

	test("levelsOf: off, then the model's efforts in omp's order; just off when it can't think", () => {
		expect(levelsOf(model("a", "x", ["high", "low", "max", "medium"]))).toEqual(["off", "low", "medium", "high", "max"]);
		expect(levelsOf(model("a", "x"))).toEqual(["off"]);
		expect(levelsOf({ provider: "a", id: "x", reasoning: false, thinking: { efforts: ["high"] } })).toEqual(["off"]);
		expect(levelsOf(undefined)).toEqual(["off"]);
	});

	test("findModel: by provider and id; an id alone prefers the usable models and refuses several providers", () => {
		const direct = model("anthropic", "claude-opus-5");
		const routed = model("agentrouter", "claude-opus-5");
		const keyless = model("openrouter", "gpt-6");
		const registry = (available: OmpModel[], all: OmpModel[]): ModelRegistry => ({
			getAvailable: () => available,
			getAll: () => all,
			find: (p, id) => all.find(m => m.provider === p && m.id === id),
		});
		const r = registry([direct], [direct, routed, keyless]);
		expect(findModel(r, "agentrouter", "claude-opus-5")).toBe(routed);
		expect(findModel(r, "anthropic", "nope")).toBe("unknown");
		expect(findModel(r, undefined, "claude-opus-5")).toBe(direct);
		expect(findModel(r, undefined, "gpt-6")).toBe(keyless); // omp knows it: setModel then says there's no key
		expect(findModel(r, undefined, "nope")).toBe("unknown");
		expect(findModel(registry([direct, routed], [direct, routed]), undefined, "claude-opus-5")).toBe("ambiguous");
		expect(findModel(undefined, "anthropic", "claude-opus-5")).toBe("unknown");
	});
});

describe("routes", () => {
	test("/v1/hello", async () => {
		const reply = await call("GET", "/v1/hello");
		expect(reply.status).toBe(200);
		expect(reply.body).toEqual({ protocol: PROTOCOL, bridgeVersion: BRIDGE_VERSION, ...INFO, capabilities: [...CAPABILITIES] });
		expect(CAPABILITIES).toEqual(expect.arrayContaining(["session", "mode", "compact", "btw", "composer", "command", "commands", "quit", "approval"]));
		expect(PROTOCOL).toBe(1);
		expect(BRIDGE_VERSION).toBe("1.0.0");
	});

	test("/v1/status", async () => {
		const none = { ask: null, planReview: null, approvals: [] };
		expect((await call("GET", "/v1/status")).body).toEqual({ state: "idle", lastActive: 1794000000000, pending: none });
		idle = false;
		expect((await call("GET", "/v1/status")).body).toEqual({ state: "working", lastActive: 1794000000000, pending: none });
	});

	test("unknown path is 404, wrong method is 405", async () => {
		expect((await call("GET", "/v1/nope")).status).toBe(404);
		expect((await call("POST", "/v1/hello", { body: "{}" })).status).toBe(405);
		expect((await call("GET", "/v1/prompt")).status).toBe(405);
	});

	test("/v1/abort calls abort", async () => {
		const reply = await call("POST", "/v1/abort", { body: "{}" });
		expect(reply).toEqual({ status: 200, body: { ok: true } });
		expect(aborts).toBe(1);
		expect((await call("POST", "/v1/abort")).status).toBe(200);
		expect(aborts).toBe(2);
	});
});

describe("prompt delivery", () => {
	test("idle: sendUserMessage(text) with no options, deliveredAs now", async () => {
		const reply = await prompt({ text: "(voice) run the tests", mode: "auto" });
		expect(reply).toEqual({ status: 200, body: { deliveredAs: "now" } });
		expect(calls).toEqual([["(voice) run the tests"]]);
	});

	test("idle: steer and followUp still start a turn", async () => {
		expect((await prompt({ text: "a", mode: "steer" })).body).toEqual({ deliveredAs: "now" });
		expect((await prompt({ text: "b", mode: "followUp" })).body).toEqual({ deliveredAs: "now" });
		expect(calls).toEqual([["a"], ["b"]]);
	});

	test("mode defaults to auto", async () => {
		idle = false;
		expect((await prompt({ text: "queued" })).body).toEqual({ deliveredAs: "followUp" });
		expect(calls).toEqual([["queued", { deliverAs: "followUp" }]]);
	});

	test("busy + auto: followUp", async () => {
		idle = false;
		const reply = await prompt({ text: "next", mode: "auto" });
		expect(reply).toEqual({ status: 200, body: { deliveredAs: "followUp" } });
		expect(calls).toEqual([["next", { deliverAs: "followUp" }]]);
	});

	test("busy + followUp: followUp", async () => {
		idle = false;
		expect((await prompt({ text: "next", mode: "followUp" })).body).toEqual({ deliveredAs: "followUp" });
		expect(calls).toEqual([["next", { deliverAs: "followUp" }]]);
	});

	test("busy + steer: steer", async () => {
		idle = false;
		const reply = await prompt({ text: "stop that", mode: "steer" });
		expect(reply).toEqual({ status: 200, body: { deliveredAs: "steer" } });
		expect(calls).toEqual([["stop that", { deliverAs: "steer" }]]);
	});

	test("400 for bad JSON, a non-object, empty or missing text, or an unknown mode", async () => {
		expect((await call("POST", "/v1/prompt", { body: "{not json" })).status).toBe(400);
		expect((await call("POST", "/v1/prompt", { body: "" })).status).toBe(400);
		expect((await prompt(["hi"])).status).toBe(400);
		expect((await prompt("hi")).status).toBe(400);
		expect((await prompt({ text: "" })).status).toBe(400);
		expect((await prompt({ text: "   \n" })).status).toBe(400);
		expect((await prompt({ text: 42 })).status).toBe(400);
		expect((await prompt({ mode: "auto" })).status).toBe(400);
		expect((await prompt({ text: "hi", mode: "now" })).status).toBe(400);
		expect(calls).toEqual([]);
	});

	test("a throwing sendUserMessage becomes a 500 with its message", async () => {
		failSend = "throw";
		const reply = await prompt({ text: "hi" });
		expect(reply).toEqual({ status: 500, body: { error: "send exploded" } });
	});

	test("a rejected sendUserMessage promise is absorbed", async () => {
		failSend = "reject";
		expect((await prompt({ text: "hi" })).body).toEqual({ deliveredAs: "now" });
		// The server still answers afterwards.
		expect((await call("GET", "/v1/status")).status).toBe(200);
	});
});

// ---- SSE ----------------------------------------------------------------------------------------

// Anything a test waits for (socket data, subscribers, native calls) calls `changed()`; `until`
// re-checks on each change instead of sleeping. bun's per-test timeout catches a hang.
let change = Promise.withResolvers<void>();
function changed(): void {
	change.resolve();
	change = Promise.withResolvers<void>();
}
async function until(check: () => boolean): Promise<void> {
	while (!check()) await change.promise;
}

type Sse = { text(): string; has(needle: string): Promise<void>; close(): void };

/** An authorized SSE client on a raw socket; resolves once the stream is open and subscribed. */
async function sse(path = "/v1/events", target = { port, token: TOKEN }): Promise<Sse> {
	const raw = [`GET ${path} HTTP/1.1`, `Host: 127.0.0.1:${target.port}`, `Authorization: Bearer ${target.token}`, "", ""].join("\r\n");
	let data = "";
	const socket = connect(target.port, "127.0.0.1", () => socket.write(raw));
	socket.on("data", (c: Buffer) => {
		data += c.toString("utf8");
		changed();
	});
	socket.on("error", () => {});
	const client: Sse = {
		text: () => data,
		has: needle => until(() => data.includes(needle)),
		close: () => socket.destroy(),
	};
	await client.has(": connected");
	return client;
}

const frame = (name: string, data: unknown) => `event: ${name}\ndata: ${JSON.stringify(data)}\n\n`;
const noSubscribers = () => until(() => subscribers === 0);

describe("events (SSE)", () => {
	test("same auth rules as every endpoint: 401, 403 Origin, 403 Host, 405 for POST", async () => {
		expect((await call("GET", "/v1/events", { auth: null })).status).toBe(401);
		expect((await call("GET", "/v1/events", { auth: "Bearer nope" })).status).toBe(401);
		expect((await call("GET", "/v1/events", { origin: "https://example.com" })).status).toBe(403);
		expect((await call("GET", "/v1/events", { host: `localhost:${port}` })).status).toBe(403);
		expect((await call("POST", "/v1/events", { body: "{}" })).status).toBe(405);
		expect(subscribers).toBe(0);
	});

	test("200 text/event-stream, then every event as `event: <name>` + `data: <json>`", async () => {
		const client = await sse();
		const head = client.text().toLowerCase();
		expect(head.startsWith("http/1.1 200")).toBe(true);
		expect(head).toContain("content-type: text/event-stream");

		hub.emit("state", { state: "working" });
		hub.openApproval("tc-1", "bash");
		hub.closeApproval("tc-1");
		hub.openPlan("rev-1", "PLAN");
		hub.closePlan("rev-1");
		hub.emit("state", { state: "idle" });
		hub.emit("turn_end", {});
		await client.has(frame("turn_end", {}));
		const expected = [
			frame("state", { state: "working" }),
			frame("approval_open", { toolCallId: "tc-1", toolName: "bash" }),
			frame("approval_closed", { toolCallId: "tc-1" }),
			frame("plan_review_open", { reviewId: "rev-1", title: "PLAN" }),
			frame("plan_review_closed", { reviewId: "rev-1" }),
			frame("state", { state: "idle" }),
			frame("turn_end", {}),
		];
		let at = 0;
		for (const f of expected) {
			const i = client.text().indexOf(f, at);
			expect(i).toBeGreaterThanOrEqual(at);
			at = i + f.length;
		}
		client.close();
		await noSubscribers();
	});

	test("several clients each get the events; a query string is accepted", async () => {
		const a = await sse();
		const b = await sse("/v1/events?dialogs=1");
		expect(subscribers).toBe(2);
		hub.openApproval("tc-2", "edit");
		await a.has(frame("approval_open", { toolCallId: "tc-2", toolName: "edit" }));
		await b.has(frame("approval_open", { toolCallId: "tc-2", toolName: "edit" }));
		a.close();
		b.close();
		await noSubscribers();
	});

	// Real interval on purpose: the keepalive is the handler's own setInterval (100 ms in these tests).
	test("keepalive comments while quiet", async () => {
		const client = await sse();
		await client.has(": keepalive\n\n");
		client.close();
		await noSubscribers();
	});

	test("a client that disconnects is dropped and later events don't fail", async () => {
		const client = await sse();
		expect(subscribers).toBe(1);
		client.close();
		await noSubscribers();
		hub.emit("state", { state: "working" });
		expect((await call("GET", "/v1/status")).status).toBe(200);
	});

	test("closeAll ends every stream (the bridge is stopping)", async () => {
		const client = await sse();
		hub.closeAll();
		await noSubscribers();
		client.close();
	});
});

// ---- open dialogs --------------------------------------------------------------------------------

const QUESTIONS = [
	{ id: "color", question: "Pick a color", options: ["Red", "Green", "Blue"], multi: false, defaults: ["Red"], required: true },
	{ id: "sizes", question: "Which sizes?", options: ["S", "M", "L"], multi: true, defaults: [], required: false },
];
const answerAsk = (body: unknown) => call("POST", "/v1/ask/answer", { body: JSON.stringify(body) });
const answerPlan = (body: unknown) => call("POST", "/v1/plan-review/answer", { body: JSON.stringify(body) });

describe("status pending", () => {
	test("ask, plan review and approvals in the dialog.rs shape", async () => {
		void hub.openAsk("call-1", QUESTIONS);
		hub.openPlan("rev-1", null);
		hub.openApproval("tc-1", "bash");
		hub.openApproval("tc-2", "edit");
		hub.openApproval("tc-1", "bash"); // reported twice: listed once
		expect((await call("GET", "/v1/status")).body.pending).toEqual({
			ask: { callId: "call-1", questions: QUESTIONS },
			planReview: { reviewId: "rev-1", title: null },
			approvals: [
				{ toolCallId: "tc-1", toolName: "bash" },
				{ toolCallId: "tc-2", toolName: "edit" },
			],
		});

		hub.closeApproval("tc-1");
		hub.closePlan("rev-other"); // not the open review: ignored
		expect((await call("GET", "/v1/status")).body.pending).toEqual({
			ask: { callId: "call-1", questions: QUESTIONS },
			planReview: { reviewId: "rev-1", title: null },
			approvals: [{ toolCallId: "tc-2", toolName: "edit" }],
		});

		hub.closeAsk("call-1");
		hub.closePlan("rev-1");
		hub.clearApprovals();
		expect((await call("GET", "/v1/status")).body.pending).toEqual({ ask: null, planReview: null, approvals: [] });
	});
});

describe("POST /v1/ask/answer", () => {
	test("200 hands the answer to the open ask; a second answer is 409", async () => {
		const answered = hub.openAsk("call-1", QUESTIONS);
		const reply = await answerAsk({
			callId: "call-1",
			answers: [
				{ id: "color", selected: ["Blue"] },
				{ id: "sizes", selected: ["S", "L"], custom: "  XL  " },
			],
		});
		expect(reply).toEqual({ status: 200, body: { ok: true } });
		expect(await answered).toEqual([
			{ id: "color", selected: ["Blue"] },
			{ id: "sizes", selected: ["S", "L"], custom: "XL" },
		]);
		const again = [
			{ id: "color", selected: ["Red"] },
			{ id: "sizes", selected: [] },
		];
		expect((await answerAsk({ callId: "call-1", answers: again })).status).toBe(409);
	});

	test("custom text alone answers a single-select question", async () => {
		const answered = hub.openAsk("call-1", QUESTIONS);
		const answers = [
			{ id: "color", selected: [], custom: "Purple" },
			{ id: "sizes", selected: [] },
		];
		expect((await answerAsk({ callId: "call-1", answers })).status).toBe(200);
		expect(await answered).toEqual(answers);
	});

	test("a form ask takes answers to some questions; its own check judges them", async () => {
		const seen: unknown[] = [];
		const answered = hub.openAsk("call-1", QUESTIONS, answers => {
			seen.push(answers);
			return answers.some(a => a.id === "sizes") ? undefined : "Which sizes?: Select at least one";
		});
		const color = { id: "color", selected: ["Blue"] };
		expect(await answerAsk({ callId: "call-1", answers: [color] })).toEqual({ status: 400, body: { error: "Which sizes?: Select at least one" } });
		const sizes = { id: "sizes", selected: ["M"] };
		expect(await answerAsk({ callId: "call-1", answers: [sizes] })).toEqual({ status: 200, body: { ok: true } });
		expect(await answered).toEqual([sizes]);
		expect(seen).toEqual([[color], [sizes]]);
	});

	test("400 unless every open question is answered; the ask stays open", async () => {
		const answered = hub.openAsk("call-1", QUESTIONS);
		const reply = await answerAsk({ callId: "call-1", answers: [{ id: "color", selected: ["Red"] }] });
		expect(reply).toEqual({ status: 400, body: { error: "every question needs an answer (sizes has none)" } });
		expect((await call("GET", "/v1/status")).body.pending).toMatchObject({ ask: { callId: "call-1" } });
		const all = [
			{ id: "color", selected: ["Red"] },
			{ id: "sizes", selected: [] },
		];
		expect((await answerAsk({ callId: "call-1", answers: all })).status).toBe(200);
		expect(await answered).toEqual(all);
	});

	test("409 when no ask is open, or another one is", async () => {
		const ok = { id: "color", selected: ["Red"] };
		expect((await answerAsk({ callId: "call-1", answers: [ok] })).status).toBe(409);
		void hub.openAsk("call-2", QUESTIONS);
		expect((await answerAsk({ callId: "call-1", answers: [ok] })).status).toBe(409);
		hub.closeAsk("call-2");
		expect((await answerAsk({ callId: "call-2", answers: [ok] })).status).toBe(409);
	});

	test("400 for labels that aren't options and other malformed answers", async () => {
		void hub.openAsk("call-1", QUESTIONS);
		const bad = [
			{ answers: [{ id: "color", selected: ["Red"] }] }, // no callId
			{ callId: "call-1" }, // no answers
			{ callId: "call-1", answers: [] },
			{ callId: "call-1", answers: ["Red"] },
			{ callId: "call-1", answers: [{ id: "color", selected: ["Purple"] }] }, // not an option
			{ callId: "call-1", answers: [{ id: "color", selected: ["red"] }] }, // labels are exact
			{ callId: "call-1", answers: [{ id: "shape", selected: ["Red"] }] }, // no such question
			{ callId: "call-1", answers: [{ id: "color", selected: ["Red", "Blue"] }] }, // single-select
			{ callId: "call-1", answers: [{ id: "color", selected: [] }] }, // single-select needs something
			{ callId: "call-1", answers: [{ id: "color", selected: [], custom: "   " }] },
			{ callId: "call-1", answers: [{ id: "color", selected: "Red" }] },
			{ callId: "call-1", answers: [{ id: "color", selected: ["Red"], custom: 5 }] },
			{ callId: "call-1", answers: [{ id: "sizes", selected: ["S", "S"] }] },
			{
				callId: "call-1",
				answers: [
					{ id: "color", selected: ["Red"] },
					{ id: "color", selected: ["Blue"] },
				],
			},
		];
		for (const body of bad) expect({ body, status: (await answerAsk(body)).status }).toEqual({ body, status: 400 });
		// Still open and answerable.
		const all = [
			{ id: "color", selected: ["Red"] },
			{ id: "sizes", selected: [] },
		];
		expect((await answerAsk({ callId: "call-1", answers: all })).status).toBe(200);
	});

	test("400 with the form's reason when its rules refuse the answer; the ask stays open", async () => {
		const answered = hub.openAsk("call-1", QUESTIONS, answers => (answers[1].selected.length === 0 ? "Which sizes?: Select at least one" : undefined));
		const none = [
			{ id: "color", selected: ["Red"] },
			{ id: "sizes", selected: [] },
		];
		expect(await answerAsk({ callId: "call-1", answers: none })).toEqual({ status: 400, body: { error: "Which sizes?: Select at least one" } });
		expect((await call("GET", "/v1/status")).body.pending).toMatchObject({ ask: { callId: "call-1" } });
		const some = [
			{ id: "color", selected: ["Red"] },
			{ id: "sizes", selected: ["M"] },
		];
		expect((await answerAsk({ callId: "call-1", answers: some })).status).toBe(200);
		expect(await answered).toEqual(some);
	});

	test("auth and content-type rules apply", async () => {
		void hub.openAsk("call-1", QUESTIONS);
		const body = JSON.stringify({ callId: "call-1", answers: [{ id: "color", selected: ["Red"] }] });
		expect((await call("POST", "/v1/ask/answer", { body, auth: null })).status).toBe(401);
		expect((await call("POST", "/v1/ask/answer", { body, origin: "null" })).status).toBe(403);
		expect((await call("POST", "/v1/ask/answer", { body, contentType: "text/plain" })).status).toBe(415);
		expect((await call("GET", "/v1/ask/answer")).status).toBe(405);
		expect((await call("GET", "/v1/status")).body.pending).toMatchObject({ ask: { callId: "call-1" } });
	});
});

describe("POST /v1/plan-review/answer", () => {
	test("200 when omp accepts it", async () => {
		expect(await answerPlan({ reviewId: "rev-1", choice: "execute" })).toEqual({ status: 200, body: { ok: true } });
		expect(await answerPlan({ reviewId: "rev-1", choice: "refine", feedback: " add a test step " })).toEqual({ status: 200, body: { ok: true } });
		for (const choice of ["compact", "keep", "save"]) expect((await answerPlan({ reviewId: "rev-1", choice })).status).toBe(200);
		expect(planCalls).toEqual([
			["rev-1", "execute", undefined],
			["rev-1", "refine", "add a test step"],
			["rev-1", "compact", undefined],
			["rev-1", "keep", undefined],
			["rev-1", "save", undefined],
		]);
	});

	test("409 when omp refuses it", async () => {
		planResult = false;
		expect((await answerPlan({ reviewId: "rev-gone", choice: "keep" })).status).toBe(409);
		expect(planCalls).toEqual([["rev-gone", "keep", undefined]]);
	});

	test("400 for refine without feedback, unknown choices and missing ids", async () => {
		const bad = [
			{ reviewId: "rev-1", choice: "refine" },
			{ reviewId: "rev-1", choice: "refine", feedback: "  " },
			{ reviewId: "rev-1", choice: "approve" },
			{ reviewId: "rev-1" },
			{ choice: "execute" },
			{ reviewId: "", choice: "execute" },
			{ reviewId: "rev-1", choice: "execute", feedback: 3 },
		];
		for (const body of bad) expect({ body, status: (await answerPlan(body)).status }).toEqual({ body, status: 400 });
		expect(planCalls).toEqual([]);
	});

	test("a throwing resolvePlanReview becomes a 500", async () => {
		planResult = "throw";
		expect(await answerPlan({ reviewId: "rev-1", choice: "execute" })).toEqual({ status: 500, body: { error: "resolvePlanReview exploded" } });
	});
});

// ---- session, modes, compaction, side questions, input box, commands, quit, approvals ---------------

const post = (path: string, body: unknown) => call("POST", path, { body: JSON.stringify(body) });

describe("/v1/session", () => {
	test("GET: the session state", async () => {
		expect(await call("GET", "/v1/session")).toEqual({ status: 200, body: SESSION0 });
	});

	test("POST: the parts given, trimmed, then the new state", async () => {
		const reply = await post("/v1/session", { name: "  voice-test ", toolsExpanded: true, fast: true, theme: " dark " });
		expect(reply).toEqual({ status: 200, body: { ...SESSION0, name: "voice-test", toolsExpanded: true, fast: true } });
		expect(sessionCalls).toEqual([{ name: "voice-test", toolsExpanded: true, fast: true, theme: "dark" }]);
		expect((await post("/v1/session", { fast: false })).body).toMatchObject({ fast: false });
		expect(sessionCalls[1]).toEqual({ fast: false });
	});

	test("400 for bad values or nothing to change; nothing is called", async () => {
		const bad: Array<[unknown, string]> = [
			[{}, "give a name, toolsExpanded, fast or theme"],
			[{ name: "  " }, "name must be a non-empty string"],
			[{ name: 3 }, "name must be a non-empty string"],
			[{ toolsExpanded: "yes" }, "toolsExpanded must be true or false"],
			[{ fast: 1 }, "fast must be true or false"],
			[{ theme: "" }, "theme must be a non-empty string"],
		];
		for (const [body, error] of bad) expect(await post("/v1/session", body)).toEqual({ status: 400, body: { error } });
		expect(sessionCalls).toEqual([]);
	});

	test("a part this session can't change: its 422", async () => {
		sessionRefusal = new HttpError(422, "this model has no fast mode");
		expect(await post("/v1/session", { fast: true })).toEqual({ status: 422, body: { error: "this model has no fast mode" } });
	});

	test("405 for other methods", async () => {
		expect((await call("DELETE", "/v1/session")).status).toBe(405);
	});
});

describe("POST /v1/mode", () => {
	test("passes only the fields omp takes; the reply is the flat modes", async () => {
		expect(await post("/v1/mode", { mode: "plan", action: "enter" })).toEqual({
			status: 200,
			body: { modes: { plan: "active", vibe: "inactive", goal: "inactive", loop: "inactive", objective: null } },
		});
		await post("/v1/mode", { mode: "goal", action: "enter", objective: "  ship it " });
		await post("/v1/mode", { mode: "loop", action: "enter", prompt: " again " });
		await post("/v1/mode", { mode: "loop", action: "enter" });
		await post("/v1/mode", { mode: "goal", action: "pause" });
		expect(modeCalls).toEqual([
			{ mode: "plan", action: "enter" },
			{ mode: "goal", action: "enter", objective: "ship it" },
			{ mode: "loop", action: "enter", prompt: "again" },
			{ mode: "loop", action: "enter" },
			{ mode: "goal", action: "pause" },
		]);
	});

	test("400 for actions a mode doesn't take and fields it doesn't use; nothing is called", async () => {
		const bad: Array<[unknown, string]> = [
			[{ mode: "zen", action: "enter" }, 'mode must be "plan", "vibe", "goal" or "loop"'],
			[{ mode: "plan", action: "pause" }, "plan takes enter, exit"],
			[{ mode: "goal", action: "exit" }, "goal takes enter, pause, resume, drop"],
			[{ mode: "goal", action: "enter" }, "a goal needs an objective"],
			[{ mode: "plan", action: "enter", objective: "x" }, "only goal enter takes an objective"],
			[{ mode: "plan", action: "enter", prompt: "x" }, "only loop enter takes a prompt"],
			[{ mode: "loop", action: "enter", prompt: " " }, "prompt must be a non-empty string"],
		];
		for (const [body, error] of bad) expect(await post("/v1/mode", body)).toEqual({ status: 400, body: { error } });
		expect(modeCalls).toEqual([]);
	});

	test("omp's refusals: busy and conflict 409, disabled 422, invalid 400; no mode control 422", async () => {
		const refuse = (code: string, message: string): ModeResult => ({ ok: false, code, message, state: {} });
		const cases: Array<[ModeResult | undefined, number, string]> = [
			[refuse("busy", "The session is busy"), 409, "The session is busy"],
			[refuse("conflict", "Exit goal mode first."), 409, "Exit goal mode first."],
			[refuse("disabled", "Plan mode is disabled"), 422, "Plan mode is disabled"],
			[refuse("invalid_request", "There is no paused goal to resume."), 400, "There is no paused goal to resume."],
			[undefined, 422, "this session has no mode control (not the interactive TUI)"],
		];
		for (const [result, status, error] of cases) {
			modeResult = result;
			expect(await post("/v1/mode", { mode: "goal", action: "resume" })).toEqual({ status, body: { error } });
		}
	});
});

describe("POST /v1/compact", () => {
	test("started, with the focus when one is given", async () => {
		expect(await post("/v1/compact", {})).toEqual({ status: 200, body: { started: true } });
		expect(await post("/v1/compact", { focus: "  keep the plan " })).toEqual({ status: 200, body: { started: true } });
		expect(compactCalls).toEqual([undefined, "keep the plan"]);
	});

	test("omp's refusal comes back as it is; a bad focus is 400", async () => {
		compactRefusal = new HttpError(409, "Nothing to compact (session too small)");
		expect(await post("/v1/compact", {})).toEqual({ status: 409, body: { error: "Nothing to compact (session too small)" } });
		expect((await post("/v1/compact", { focus: 3 })).status).toBe(400);
	});
});

describe("POST /v1/btw", () => {
	test("the side answer", async () => {
		expect(await post("/v1/btw", { text: " what is 2+2? " })).toEqual({ status: 200, body: { text: "Four." } });
		expect(btwCalls).toEqual(["what is 2+2?"]);
		expect(btwSignals[0].aborted).toBe(false);
	});

	test("504 after the timeout, and the side turn is aborted", async () => {
		btwAnswer = "hang";
		expect(await post("/v1/btw", { text: "slow?" })).toEqual({ status: 504, body: { error: "no answer within 0 s" } });
		expect(btwSignals[0].aborted).toBe(true);
	});

	test("400 without text", async () => {
		expect((await post("/v1/btw", { text: "  " })).status).toBe(400);
		expect(btwCalls).toEqual([]);
	});
});

describe("/v1/composer", () => {
	test("GET, then set, append, send and clear", async () => {
		expect(await call("GET", "/v1/composer")).toEqual({ status: 200, body: { text: "", images: 0 } });
		expect(await post("/v1/composer", { action: "set", text: "fix the" })).toEqual({ status: 200, body: { text: "fix the" } });
		expect((await post("/v1/composer", { action: "append", text: " tests" })).body).toEqual({ text: "fix the tests" });
		expect((await post("/v1/composer", { action: "send" })).body).toEqual({ text: "" });
		expect(sent).toEqual(["fix the tests"]);
		box = { text: "draft", images: 0 };
		expect((await post("/v1/composer", { action: "clear" })).body).toEqual({ text: "" });
	});

	test("send on an empty box 409; no box 422; bad bodies 400", async () => {
		expect(await post("/v1/composer", { action: "send" })).toEqual({ status: 409, body: { error: "the input box is empty" } });
		const bad = [{ action: "type" }, { action: "set" }, { action: "append", text: "" }, { action: "clear", text: "x" }, { action: "send", text: "x" }];
		for (const body of bad) expect({ body, status: (await post("/v1/composer", body)).status }).toEqual({ body, status: 400 });
		box = null;
		expect((await call("GET", "/v1/composer")).status).toBe(422);
		expect((await post("/v1/composer", { action: "set", text: "x" })).status).toBe(422);
	});
});

describe("POST /v1/command", () => {
	test("runs a slash command when the input box is empty", async () => {
		expect(await post("/v1/command", { text: " /rename voice-test " })).toEqual({ status: 200, body: { ok: true } });
		expect(commandsRun).toEqual(["/rename voice-test"]);
	});

	test("replies once omp's handler is done: a /rename shows in GET /v1/session at once", async () => {
		expect(await post("/v1/command", { text: "/rename voice command" })).toEqual({ status: 200, body: { ok: true } });
		expect((await call("GET", "/v1/session")).body).toMatchObject({ name: "voice command" });
	});

	test("a command still running after commandSettleMs: replies then, the command goes on", async () => {
		commandHangs = true;
		// The cap is the bridge's own real timer (commandSettleMs: 200), so this waits for it.
		const t0 = Date.now();
		expect(await post("/v1/command", { text: "/compact" })).toEqual({ status: 200, body: { ok: true } });
		expect(Date.now() - t0).toBeGreaterThanOrEqual(150);
		expect(commandsRun).toEqual(["/compact"]);
	});

	test("409 with a draft or pending images, which stay; 422 without a box; 400 for non-commands", async () => {
		box = { text: "half a thought", images: 0 };
		expect(await post("/v1/command", { text: "/context" })).toEqual({ status: 409, body: { error: "the input box isn't empty" } });
		expect(box.text).toBe("half a thought");
		box = { text: "", images: 1 };
		expect((await post("/v1/command", { text: "/context" })).status).toBe(409);
		box = null;
		expect((await post("/v1/command", { text: "/context" })).status).toBe(422);
		for (const text of ["context", "/", "/ x", "/a\n/b", 5]) expect((await post("/v1/command", { text })).status).toBe(400);
		expect(commandsRun).toEqual([]);
	});
});

describe("GET /v1/commands", () => {
	test("the session's commands; 405 for POST", async () => {
		expect(await call("GET", "/v1/commands")).toEqual({ status: 200, body: { commands: COMMANDS } });
		expect((await post("/v1/commands", {})).status).toBe(405);
	});
});

describe("POST /v1/quit", () => {
	test("replies first, then quits", async () => {
		const reply = await post("/v1/quit", {});
		expect(reply).toEqual({ status: 200, body: { ok: true } });
		await tickUntil(() => quits === 1);
		expect((await call("GET", "/v1/quit")).status).toBe(405);
		expect(quits).toBe(1);
	});
});

describe("POST /v1/approval", () => {
	test("hands the decision on; its refusal is 409; bad bodies 400", async () => {
		expect(await post("/v1/approval", { toolCallId: "tc-1", decision: "approve" })).toEqual({ status: 200, body: { ok: true } });
		approvalOutcome = "that approval is not open";
		expect(await post("/v1/approval", { toolCallId: "tc-2", decision: "deny" })).toEqual({ status: 409, body: { error: "that approval is not open" } });
		expect(approvalCalls).toEqual([
			["tc-1", "approve"],
			["tc-2", "deny"],
		]);
		for (const body of [{ decision: "approve" }, { toolCallId: "tc-1", decision: "yes" }]) expect((await post("/v1/approval", body)).status).toBe(400);
		expect(approvalCalls.length).toBe(2);
	});
});

describe("session helpers", () => {
	test("modesOf flattens omp's mode state", () => {
		const state = { plan: { status: "paused" }, vibe: { status: "active" }, goal: { status: "active", objective: "ship", tokenBudget: 5 }, loop: { status: "weird" } };
		expect(modesOf(state)).toEqual({ plan: "paused", vibe: "active", goal: "active", loop: "inactive", objective: "ship" });
		expect(modesOf({ goal: { status: "inactive", objective: "old" } })).toEqual({ plan: "inactive", vibe: "inactive", goal: "inactive", loop: "inactive", objective: null });
		expect(modesOf(undefined).plan).toBe("inactive");
	});

	test("tierFamily follows omp's /fast families", () => {
		expect(tierFamily({ provider: "anthropic", id: "claude-haiku-4-5", api: "anthropic-messages" })).toBe("anthropic");
		expect(tierFamily({ provider: "openai-codex", id: "gpt-6" })).toBe("openai");
		expect(tierFamily({ provider: "google-vertex", id: "gemini" })).toBe("google");
		expect(tierFamily({ provider: "openrouter", id: "x", identity: { class: "gemini" } })).toBe("google");
		expect(tierFamily({ provider: "openrouter", id: "x", identity: { class: "llama" } })).toBeUndefined();
		expect(tierFamily({ provider: "ollama", id: "qwen" })).toBeUndefined();
		expect(tierFamily(undefined)).toBeUndefined();
	});

	test("jobsOf: running then recent, each once, labelled", () => {
		const snapshot = {
			running: [{ id: "a", label: "cargo test", status: "running" }, { id: "b", intent: "Watching logs", type: "bash", status: "running" }],
			recent: [{ id: "a", status: "completed" }, { id: "c", type: "task", status: "failed" }, { label: "no id" }],
		};
		expect(jobsOf(snapshot)).toEqual([
			{ id: "a", label: "cargo test", status: "running" },
			{ id: "b", label: "Watching logs", status: "running" },
			{ id: "c", label: "task", status: "failed" },
		]);
		expect(jobsOf(null)).toEqual([]);
	});

	test("commandList: built-ins, skills, extension, prompt, then file commands; a name or alias once", () => {
		const list = commandList(
			[{ name: "model", aliases: ["models", "switch"], description: "Switch\n model" }, { name: "plan", description: "Plan mode" }],
			[
				{ name: "review", description: "Review", source: "prompt" },
				{ name: "hello", description: "Hi", source: "extension" },
				{ name: "skill:git", description: "Git", source: "skill" },
				{ name: "plan", description: "shadowed", source: "extension" },
			],
			[{ name: "switch", description: "taken by an alias" }, { name: "deploy", description: "Deploy it" }],
		);
		expect(list).toEqual([
			{ name: "model", description: "Switch model", source: "builtin", aliases: ["models", "switch"] },
			{ name: "plan", description: "Plan mode", source: "builtin", aliases: [] },
			{ name: "skill:git", description: "Git", source: "skill", aliases: [] },
			{ name: "hello", description: "Hi", source: "extension", aliases: [] },
			{ name: "review", description: "Review", source: "prompt", aliases: [] },
			{ name: "deploy", description: "Deploy it", source: "file", aliases: [] },
		]);
	});
});

describe("ApprovalGate", () => {
	/** A fake omp approval dialog: stays up until answered, resolves undefined→"deny" when aborted. */
	function dialog() {
		const fake = {
			opened: 0,
			closed: 0,
			answer: (_r: unknown) => {},
			approve: ((_req, opts) => {
				fake.opened++;
				const { promise, resolve } = Promise.withResolvers<unknown>();
				fake.answer = r => {
					fake.closed++;
					resolve(r);
				};
				opts?.signal?.addEventListener("abort", () => fake.answer("deny"), { once: true });
				return promise;
			}) as ApproveFn,
		};
		return fake;
	}
	const one = [{ toolCallId: "tc-1", toolName: "bash" }];

	test("voice first: the dialog closes and omp gets once or deny", async () => {
		const gate = new ApprovalGate();
		for (const [decision, want] of [["approve", "once"], ["deny", "deny"]] as const) {
			const d = dialog();
			const result = gate.wrap(d.approve)({ full: "Run bash?" });
			expect(gate.answer("tc-1", decision, one)).toBe(true);
			expect(await result).toBe(want);
			expect(d.closed).toBe(1);
		}
	});

	test("keyboard first: omp's own answer, and the gate has nothing open after", async () => {
		const gate = new ApprovalGate();
		const d = dialog();
		const result = gate.wrap(d.approve)({ full: "Run bash?" });
		d.answer("session");
		expect(await result).toBe("session");
		expect(gate.answer("tc-1", "approve", one)).toBe("more than one approval is open; answer them on the keyboard");
	});

	test("refuses an approval that isn't open, and several at once", async () => {
		const gate = new ApprovalGate();
		const a = dialog();
		const b = dialog();
		const ra = gate.wrap(a.approve)({});
		const rb = gate.wrap(b.approve)({});
		expect(gate.answer("tc-9", "approve", one)).toBe("that approval is not open");
		const two = [...one, { toolCallId: "tc-2", toolName: "edit" }];
		expect(gate.answer("tc-1", "approve", two)).toBe("more than one approval is open; answer them on the keyboard");
		expect(gate.answer("tc-1", "approve", one)).toBe("more than one approval is open; answer them on the keyboard");
		a.answer("deny");
		b.answer("once");
		expect([await ra, await rb]).toEqual(["deny", "once"]);
	});

	test("an outer abort reaches the dialog", async () => {
		const gate = new ApprovalGate();
		const d = dialog();
		const outer = new AbortController();
		const result = gate.wrap(d.approve)({}, { signal: outer.signal });
		outer.abort();
		expect(await result).toBe("deny");
	});
});

// ---- the ask wrapper -----------------------------------------------------------------------------

/** A field of a fake parsed form, with what the fake rules read. */
type FakeField = FormField & { question: string; type?: string; value?: string; required?: boolean };
const opt = (label: string, extra: Partial<FormOption> = {}): FormOption => ({ value: label.toLowerCase(), label: [{ text: label }], checked: false, disabled: false, ...extra });
const COLOR: FakeField = { kind: "choice", name: "color", multi: false, other: true, question: "Pick a color", options: [opt("Red"), opt("Green"), opt("Blue")] };
const FORMS: Record<string, FakeField[]> = {
	"<form>color</form>": [COLOR],
	"<form>setup</form>": [
		{
			kind: "choice",
			name: "db",
			multi: false,
			other: true,
			question: "Which database?",
			options: [opt("SQLite", { checked: true }), opt("Postgres"), opt("Oracle", { disabled: true }), opt("  Mongo\n DB ", { value: "mongo" })],
		},
		{ kind: "choice", name: "auth", multi: true, other: false, required: true, question: "Which logins?", options: [opt("Password", { checked: true }), opt("OAuth"), opt("", { value: "saml" })] },
		{ kind: "text", name: "ttl", type: "number", value: "30", question: "Session lifetime (days)" },
	],
	"<form>text only</form>": [{ kind: "text", name: "note", value: "", question: "Note" }],
	"<form>twice</form>": [COLOR, { ...COLOR, question: "Again?" }],
	"<form>partial</form>": [
		{ kind: "text", name: "who", value: "", required: true, question: "Who?" },
		{ kind: "text", name: "pw", type: "password", value: "hunter2", question: "Password" },
		{ ...COLOR, other: false, options: [opt("Red", { checked: true }), opt("Green")] },
	],
};

/**
 * omp's form rules (`@oh-my-pi/pi-tui/html-form/data`, 18.18.5) cut down to the fake forms above: a hidden input,
 * preselected values, "Other", number inputs, required groups and required text.
 */
const KIT: FormKit = {
	parseHtmlForm: html => ({ fields: FORMS[html] ?? [] }),
	spansText: spans => spans.map(s => s.text).join(""),
	fieldQuestions: form => new Map(form.fields.map(f => [f, (f as FakeField).question])),
	defaultFormData: form => {
		const data: Record<string, unknown> = { csrf: "t0k" };
		for (const f of form.fields) {
			const value = f.kind === "text" ? KIT.textValue(f, (f as FakeField).value ?? "") : KIT.choiceValue(f, new Set(f.options.flatMap((o, i) => (o.checked ? [i] : []))));
			if (value !== undefined) data[f.name] = value;
		}
		return data;
	},
	choiceValue: (f, checked, other) => {
		if (f.kind !== "choice") throw new Error("not a choice field");
		const text = f.other ? other?.trim() : undefined;
		const values = f.options.flatMap((o, i) => (checked.has(i) && !o.disabled ? [o.value] : []));
		if (KIT.isArrayChoice(f)) return text ? [...values, text] : values;
		return text || values[0];
	},
	textValue: (f, text) => ((f as FakeField).type === "number" && text.trim() !== "" && Number.isFinite(Number(text)) ? Number(text) : text),
	fieldError: (f, value) => {
		if (f.kind === "choice") return (f as FakeField).required && Array.isArray(value) && value.length === 0 ? "Select at least one" : undefined;
		if (String(value ?? "").trim() === "") return (f as FakeField).required ? "Required" : undefined;
		return (f as FakeField).type === "number" && !Number.isFinite(Number(value)) ? "Enter a number" : undefined;
	},
	formAnswers: (form, data) => form.fields.map(f => ({ name: f.name, question: (f as FakeField).question, answer: String(data[f.name] ?? "") })),
	isArrayChoice: f => f.kind === "choice" && f.multi && f.options.length > 1,
};
const PARAMS: AskParams = { html: "<form>color</form>" };
const answersText = (data: unknown) => [{ type: "text", text: `User answers:\n${JSON.stringify(data, null, 2)}` }];

type FakeAsk = { signals: Array<AbortSignal | undefined>; answer(result: unknown): void; invoke: InvokeTool };

/** A fake native ask: stays open until answered, and fails "Ask input was cancelled" when its signal aborts. */
function nativeAsk(): FakeAsk {
	const fake: FakeAsk = {
		signals: [],
		answer: () => {},
		invoke: (_params, { signal }) => {
			fake.signals.push(signal);
			changed();
			const { promise, resolve, reject } = Promise.withResolvers<unknown>();
			fake.answer = resolve;
			const cancel = () => reject(new Error("Ask input was cancelled"));
			if (signal?.aborted) cancel();
			signal?.addEventListener("abort", cancel, { once: true });
			return promise;
		},
	};
	return fake;
}

describe("ask wrapper", () => {
	test("voice first: the native dialog is aborted and the voice answer returns as a submitted form", async () => {
		const client = await sse();
		const native = nativeAsk();
		const result = runAsk("call-1", PARAMS, undefined, native.invoke, hub, KIT);
		const questions = [{ id: "color", question: "Pick a color", options: ["Red", "Green", "Blue"], multi: false, defaults: [], required: false }];
		await client.has(frame("ask_open", { callId: "call-1", questions }));
		expect((await call("GET", "/v1/status")).body.pending).toMatchObject({ ask: { callId: "call-1", questions } });

		expect((await answerAsk({ callId: "call-1", answers: [{ id: "color", selected: ["Blue"] }] })).status).toBe(200);
		expect(await result).toEqual({
			content: answersText({ csrf: "t0k", color: "blue" }),
			details: { answers: [{ name: "color", question: "Pick a color", answer: "blue" }] },
		});
		expect(native.signals).toHaveLength(1);
		expect(native.signals[0]?.aborted).toBe(true);
		await client.has(frame("ask_closed", { callId: "call-1" }));
		expect(hub.pending().ask).toBeNull();
		client.close();
		await noSubscribers();
	});

	test("keyboard first: the native result, unchanged; the ask closes for voice", async () => {
		const native = nativeAsk();
		const result = runAsk("call-1", PARAMS, undefined, native.invoke, hub, KIT);
		expect(hub.pending().ask?.callId).toBe("call-1"); // opened synchronously with the native call
		const keyboard = { content: answersText({ csrf: "t0k", color: "red" }), details: { answers: [] } };
		native.answer(keyboard);
		expect(await result).toBe(keyboard);
		expect(native.signals[0]?.aborted).toBe(false);
		expect(hub.pending().ask).toBeNull();
		expect((await answerAsk({ callId: "call-1", answers: [{ id: "color", selected: ["Blue"] }] })).status).toBe(409);
	});

	test("the native tool's own error passes through (keyboard cancel)", async () => {
		const cancelled = new Error("Ask tool was cancelled by the user");
		let invoked = 0;
		const invoke: InvokeTool = () => {
			invoked++;
			return Promise.reject(cancelled);
		};
		await expect(runAsk("call-1", PARAMS, undefined, invoke, hub, KIT)).rejects.toBe(cancelled);
		expect(invoked).toBe(1);
		expect(hub.pending().ask).toBeNull();
	});

	test("aborting the tool call aborts the native dialog, with no second dialog", async () => {
		const native = nativeAsk();
		const outer = new AbortController();
		const result = runAsk("call-1", PARAMS, outer.signal, native.invoke, hub, KIT);
		expect(hub.pending().ask?.callId).toBe("call-1");
		outer.abort();
		await expect(result).rejects.toThrow("Ask input was cancelled");
		expect(native.signals).toHaveLength(1);
		expect(hub.pending().ask).toBeNull();
	});

	test("already aborted while queued: the native call gets the aborted signal and no voice ask opens", async () => {
		const events: string[] = [];
		hub.subscribe({ event: name => events.push(name), close: () => {} });
		const native = nativeAsk();
		const outer = new AbortController();
		outer.abort();
		await expect(runAsk("call-1", PARAMS, outer.signal, native.invoke, hub, KIT)).rejects.toThrow("Ask input was cancelled");
		expect(native.signals).toEqual([outer.signal]);
		expect(events).toEqual([]);
		expect(hub.pending().ask).toBeNull();
	});

	test("without omp's form rules, or for a form voice can't answer, the native dialog runs alone", async () => {
		const events: string[] = [];
		hub.subscribe({ event: name => events.push(name), close: () => {} });
		const unparsable: FormKit = {
			...KIT,
			parseHtmlForm: () => {
				throw new Error("bad html");
			},
		};
		const cases: Array<[AskParams, FormKit | undefined]> = [
			[PARAMS, undefined], // an omp before 18.18.3
			[{ html: "<form>nothing</form>" }, KIT], // no named field
			[PARAMS, unparsable],
		];
		for (const [params, kit] of cases) {
			const native = nativeAsk();
			const result = runAsk("call-1", params, undefined, native.invoke, hub, kit);
			native.answer("typed");
			expect(await result).toBe("typed");
			expect(native.signals).toEqual([undefined]);
		}
		expect(events).toEqual([]);
	});

	test("a wrapper bug after a voice answer closes the first dialog, then falls back to one native call", async () => {
		const native = nativeAsk();
		const outer = new AbortController();
		const buggy: FormKit = {
			...KIT,
			formAnswers: () => {
				throw new Error("bug");
			},
		};
		const result = runAsk("call-1", PARAMS, outer.signal, native.invoke, hub, buggy);
		expect((await answerAsk({ callId: "call-1", answers: [{ id: "color", selected: ["Blue"] }] })).status).toBe(200);
		await until(() => native.signals.length === 2);
		expect(native.signals[0]?.aborted).toBe(true);
		expect(native.signals[1]).toBe(outer.signal);
		const keyboard = { content: answersText({ csrf: "t0k", color: "red" }) };
		native.answer(keyboard);
		expect(await result).toBe(keyboard);
		expect(hub.pending().ask).toBeNull();
	});
});

// ---- the extension, against a fake omp ------------------------------------------------------------

type Pi = Parameters<typeof rogerrogerBridge>[0];

describe("extension (fake omp)", () => {
	test("agent_end reports idle and turn_end only once omp is idle; the session file goes to ROGERROGER_SESSIONS_DIR", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (name, handler) => {
				handlers.set(name, handler);
			},
			sendUserMessage: () => undefined,
		};
		let ompIdle = false;
		const ctx = { agent: { kind: "main" }, mode: "tui", hasUI: true, cwd: dir, isIdle: () => ompIdle };
		const fire = (name: string, event: unknown = {}) => handlers.get(name)?.(event, ctx);
		try {
			rogerrogerBridge(pi);
			fire("session_start");
			// The bridge writes its file from the server's listen callback; let the event loop run until then.
			let name: string | undefined;
			while (!name) {
				const tick = Promise.withResolvers<void>();
				setImmediate(tick.resolve);
				await tick.promise;
				name = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
			}
			const session = JSON.parse(readFileSync(join(dir, name), "utf8")) as { port: number; token: string };
			const client = await sse("/v1/events", session);

			fire("agent_start");
			fire("agent_end"); // prompts still in flight: omp isn't idle yet
			ompIdle = true;
			fire("agent_end", { willContinue: true }); // auto-compaction scheduled a continuation
			fire("agent_end");
			await client.has(frame("turn_end", {}));
			const text = client.text();
			const idleFrame = frame("state", { state: "idle" });
			expect(text.split(idleFrame).length - 1).toBe(1);
			expect(text.split(frame("turn_end", {})).length - 1).toBe(1);
			expect(text.indexOf(frame("state", { state: "working" }))).toBeLessThan(text.indexOf(idleFrame));
			client.close();

			fire("session_shutdown");
			expect(existsSync(join(dir, name))).toBe(false);
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});

	test("an interactive session serves the composer prediction while the composer is empty and omp idle", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (name, handler) => {
				handlers.set(name, handler);
			},
			sendUserMessage: () => undefined,
		};
		const editor = new FakeEditor(THEME);
		const omp = fakeOmpUi(editor);
		omp.prediction = ["run the tests", "commit it"];
		let ompIdle = true;
		const ctx = { agent: { kind: "main" }, mode: "tui", hasUI: true, cwd: dir, isIdle: () => ompIdle, ui: omp.ui };
		const fire = (name: string, event: unknown = {}) => handlers.get(name)?.(event, ctx);
		try {
			rogerrogerBridge(pi, async () => ({ CustomEditor: FakeEditor }));
			fire("session_start");
			let name: string | undefined;
			await tickUntil(() => {
				name = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
				return name !== undefined && omp.ui.getEditorComponent() !== undefined;
			});
			const session = JSON.parse(readFileSync(join(dir, name ?? ""), "utf8")) as { port: number; token: string };
			const get = async () => (await call("GET", "/v1/suggestion", { port: session.port, auth: `Bearer ${session.token}` })).body;

			expect(omp.shown()).toBe(editor); // the same editor stays on screen
			expect(await get()).toEqual({ text: "run the tests", choices: ["run the tests", "commit it"] });
			editor.text = "run";
			expect(await get()).toEqual({ text: null, choices: [] });
			editor.text = "";
			ompIdle = false;
			expect(await get()).toEqual({ text: null, choices: [] });
			ompIdle = true;
			omp.prediction = undefined; // stale: omp no longer offers it
			expect(await get()).toEqual({ text: null, choices: [] });
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});

	test("the model endpoints use omp's model, registry, setModel and thinking level", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const haiku: OmpModel = { provider: "anthropic", id: "claude-haiku-4-5", name: "Claude Haiku 4.5", reasoning: true, thinking: { efforts: ["low", "medium", "high"] } };
		const sonnet: OmpModel = { provider: "anthropic", id: "claude-sonnet-5", name: "Claude Sonnet 5", reasoning: true, thinking: { efforts: ["low", "high", "max"] } };
		const keyless: OmpModel = { provider: "openai", id: "gpt-6", name: "GPT-6" };
		let live = haiku;
		let level: string | undefined; // omp has no level for a model that can't think
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (name, handler) => {
				handlers.set(name, handler);
			},
			sendUserMessage: () => undefined,
			setModel: async m => {
				if (m === keyless) return false;
				live = m;
				return true;
			},
			getThinkingLevel: () => level,
			setThinkingLevel: l => {
				level = l;
			},
		};
		const ctx = {
			agent: { kind: "main" },
			mode: "tui",
			hasUI: true,
			cwd: dir,
			get model() {
				return live;
			},
			modelRegistry: {
				getAvailable: () => [haiku, sonnet],
				getAll: () => [haiku, sonnet, keyless],
				find: (p: string, id: string) => [haiku, sonnet, keyless].find(m => m.provider === p && m.id === id),
			},
		};
		const fire = (name: string, event: unknown = {}) => handlers.get(name)?.(event, ctx);
		try {
			rogerrogerBridge(pi);
			fire("session_start");
			let name: string | undefined;
			await tickUntil(() => {
				name = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
				return name !== undefined;
			});
			const session = JSON.parse(readFileSync(join(dir, name ?? ""), "utf8")) as { port: number; token: string };
			const opts = { port: session.port, auth: `Bearer ${session.token}` };
			const info = (m: OmpModel) => ({ provider: m.provider, id: m.id, name: m.name });

			expect((await call("GET", "/v1/model", opts)).body).toEqual({
				model: info(haiku),
				thinking: "off",
				levels: ["off", "low", "medium", "high"],
				models: [info(haiku), info(sonnet)],
			});
			const set = (body: unknown) => call("POST", "/v1/model", { ...opts, body: JSON.stringify(body) });
			expect(await set({ id: "claude-sonnet-5", thinking: "max" })).toEqual({
				status: 200,
				body: { model: info(sonnet), thinking: "max", levels: ["off", "low", "high", "max"] },
			});
			expect(live).toBe(sonnet);
			expect(await set({ provider: "openai", id: "gpt-6" })).toEqual({ status: 422, body: { error: "no API key for openai/gpt-6" } });
			expect(await set({ provider: "anthropic", id: "claude-nope" })).toEqual({ status: 400, body: { error: "omp has no model anthropic/claude-nope" } });
			expect(live).toBe(sonnet);
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});

	test("session, modes, compaction, side questions, input box, commands, quit and approvals use omp's own APIs", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const editor = new FakeEditor(THEME);
		const screen = fakeOmpUi(editor);
		const submitted: string[] = [];
		// Like omp's: an async handler that runs input hooks before it renames.
		editor.onSubmit = async text => {
			submitted.push(text);
			const { promise: hooks, resolve } = Promise.withResolvers<void>();
			setImmediate(resolve);
			await hooks;
			if (text.startsWith("/rename ")) name = text.slice("/rename ".length);
		};
		let name = "first";
		let expanded = false;
		const tiers: Record<string, string> = {};
		let modeState: unknown = { plan: { status: "inactive" }, vibe: { status: "inactive" }, goal: { status: "inactive" }, loop: { status: "inactive" } };
		const modeRequests: unknown[] = [];
		// The TUI's ctx.compact: "shown" shows a refusal on screen and resolves, "throw" rejects, "start" begins
		// (session_before_compact) and runs on.
		let compacting: "shown" | "throw" | "start" = "shown";
		const compactFocus: unknown[] = [];
		let ompIdle = true;
		let shutdowns = 0;
		const sides: unknown[] = [];
		// omp's approval dialog: answered by the keyboard (`key`) or closed by an abort ("deny").
		let key = (_answer: string) => {};
		let dialogsClosed = 0;
		const nativeApprove: ApproveFn = (_req, opts) => {
			const { promise, resolve } = Promise.withResolvers<unknown>();
			key = answer => {
				dialogsClosed++;
				resolve(answer);
			};
			opts?.signal?.addEventListener("abort", () => key("deny"), { once: true });
			return promise;
		};
		const themes: string[] = [];
		const ui = {
			...screen.ui,
			supportsEditor: true,
			getEditorText: () => editor.text,
			setEditorText: (t: string) => {
				editor.text = t;
			},
			pasteToEditor: (t: string) => {
				editor.text += t;
			},
			getToolsExpanded: () => expanded,
			setToolsExpanded: (v: boolean) => {
				expanded = v;
			},
			// omp falls back to dark when a theme can't be loaded; the bridge must never ask for an unknown one.
			setTheme: async (theme: string) => {
				themes.push(theme);
				return theme === "light" ? { success: true } : { success: false, error: `Theme not found: ${theme}` };
			},
			getAllThemes: async () => [{ name: "dark" }, { name: "light" }, { name: "broken" }],
			approve: nativeApprove,
		};
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (event, handler) => {
				handlers.set(event, handler);
			},
			sendUserMessage: () => undefined,
			getSessionName: () => name,
			setSessionName: async n => {
				name = n;
			},
			getServiceTiers: () => ({ ...tiers }),
			setServiceTier: (family, tier) => {
				if (tier) tiers[family] = tier;
				else delete tiers[family];
			},
			getCommands: () => [{ name: "hello", description: "Say hi", source: "extension" }],
		};
		const ctx = {
			agent: { kind: "main" },
			mode: "tui",
			hasUI: true,
			cwd: dir,
			isIdle: () => ompIdle,
			model: { provider: "anthropic", id: "claude-haiku-4-5", api: "anthropic-messages" },
			getContextUsage: () => ({ tokens: 5000, contextWindow: 200000, percent: 2.5 }),
			getAsyncJobSnapshot: () => ({ running: [{ id: "j1", label: "build", status: "running" }], recent: [] }),
			hasPendingMessages: () => true,
			sessionManager: { getSessionId: () => "s-1", getBranch: () => [], getUsageStatistics: () => ({ cost: 0.0123 }) },
			sessionModes: {
				getState: () => modeState,
				set: async (request: ModeRequest) => {
					modeRequests.push(request);
					if (request.mode === "vibe") return { ok: false, code: "conflict", message: "Exit plan mode first.", state: modeState };
					modeState = { ...(modeState as object), plan: { status: request.action === "enter" ? "active" : "inactive" } };
					return { ok: true, changed: true, state: modeState };
				},
			},
			compact: (focus?: string) => {
				compactFocus.push(focus);
				if (compacting === "shown") return Promise.resolve();
				if (compacting === "throw") return Promise.reject(new Error("Compaction already in progress"));
				fire("session_before_compact", { customInstructions: focus });
				return new Promise<void>(() => {});
			},
			runEphemeralTurn: async (opts: { promptText: string; tools?: boolean }) => {
				sides.push(opts);
				return { replyText: "Four." };
			},
			shutdown: () => {
				shutdowns++;
			},
			ui,
		};
		const fire = (event: string, e: unknown = {}) => handlers.get(event)?.(e, ctx);
		try {
			rogerrogerBridge(pi, async () => ({
				CustomEditor: FakeEditor,
				BUILTIN_SLASH_COMMANDS: [{ name: "compact", description: "Compact the context", aliases: [] }],
				loadSlashCommands: async ({ cwd }) => [{ name: "deploy", description: cwd === dir ? "Deploy" : "wrong folder" }],
			}));
			fire("session_start");
			let file: string | undefined;
			await tickUntil(() => {
				file = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
				return file !== undefined && screen.ui.getEditorComponent() !== undefined;
			});
			const session = JSON.parse(readFileSync(join(dir, file ?? ""), "utf8")) as { port: number; token: string };
			const opts = { port: session.port, auth: `Bearer ${session.token}` };
			const get = async (path: string) => (await call("GET", path, opts)).body;
			const send = (path: string, body: unknown) => call("POST", path, { ...opts, body: JSON.stringify(body) });

			expect(await get("/v1/session")).toEqual({
				name: "first",
				context: { tokens: 5000, window: 200000, percent: 2.5 },
				cost: 0.0123,
				modes: { plan: "inactive", vibe: "inactive", goal: "inactive", loop: "inactive", objective: null },
				fast: false,
				toolsExpanded: false,
				jobs: [{ id: "j1", label: "build", status: "running" }],
				queued: true,
			});
			// An unknown theme changes nothing; then every part at once.
			expect(await send("/v1/session", { name: "x", theme: "neon" })).toEqual({ status: 400, body: { error: "omp has no theme neon" } });
			expect(await send("/v1/session", { theme: "broken" })).toEqual({ status: 400, body: { error: "Theme not found: broken" } });
			expect(themes).toEqual(["broken"]);
			expect(name).toBe("first");
			expect((await send("/v1/session", { name: "voice-test", toolsExpanded: true, fast: true, theme: "Light" })).body).toMatchObject({ name: "voice-test", toolsExpanded: true, fast: true });
			expect(themes).toEqual(["broken", "light"]);
			expect(tiers).toEqual({ anthropic: "priority" });
			expect((await send("/v1/session", { fast: false })).body).toMatchObject({ fast: false });
			expect(tiers).toEqual({});

			expect(await send("/v1/mode", { mode: "plan", action: "enter" })).toEqual({ status: 200, body: { modes: { plan: "active", vibe: "inactive", goal: "inactive", loop: "inactive", objective: null } } });
			expect(await send("/v1/mode", { mode: "vibe", action: "enter" })).toEqual({ status: 409, body: { error: "Exit plan mode first." } });
			expect(modeRequests).toEqual([{ mode: "plan", action: "enter" }, { mode: "vibe", action: "enter" }]);

			expect(await send("/v1/compact", {})).toEqual({ status: 409, body: { error: "omp didn't compact: nothing to compact yet, or a compaction is already running" } });
			compacting = "throw";
			expect(await send("/v1/compact", {})).toEqual({ status: 409, body: { error: "Compaction already in progress" } });
			ompIdle = false;
			expect(await send("/v1/compact", {})).toEqual({ status: 409, body: { error: "omp is working; compact once it is idle" } });
			ompIdle = true;
			compacting = "start";
			expect(await send("/v1/compact", { focus: "the plan" })).toEqual({ status: 200, body: { started: true } });
			expect(compactFocus).toEqual([undefined, undefined, "the plan"]);

			expect(await send("/v1/btw", { text: "what is 2+2?" })).toEqual({ status: 200, body: { text: "Four." } });
			expect(sides).toMatchObject([{ promptText: "what is 2+2?", tools: false }]);

			editor.pendingImages = [{}];
			expect(await get("/v1/composer")).toEqual({ text: "", images: 1 });
			expect(await send("/v1/command", { text: "/context" })).toEqual({ status: 409, body: { error: "the input box isn't empty" } });
			editor.pendingImages = [];
			expect((await send("/v1/composer", { action: "set", text: "draft" })).body).toEqual({ text: "draft" });
			expect(await send("/v1/command", { text: "/context" })).toEqual({ status: 409, body: { error: "the input box isn't empty" } });
			expect(editor.text).toBe("draft");
			expect((await send("/v1/composer", { action: "append", text: " two" })).body).toEqual({ text: "draft two" });
			expect((await send("/v1/composer", { action: "send" })).body).toEqual({ text: "" });
			expect(await send("/v1/composer", { action: "send" })).toEqual({ status: 409, body: { error: "the input box is empty" } });
			expect(await send("/v1/command", { text: "/rename voice command" })).toEqual({ status: 200, body: { ok: true } });
			expect(submitted).toEqual(["draft two", "/rename voice command"]);
			expect(await get("/v1/session")).toMatchObject({ name: "voice command" });

			expect(await get("/v1/commands")).toEqual({
				commands: [
					{ name: "compact", description: "Compact the context", source: "builtin", aliases: [] },
					{ name: "hello", description: "Say hi", source: "extension", aliases: [] },
					{ name: "deploy", description: "Deploy", source: "file", aliases: [] },
				],
			});

			// omp asks through ctx.ui.approve right after reporting the approval; voice approves it once.
			expect(ui.approve).not.toBe(nativeApprove);
			fire("tool_approval_requested", { toolCallId: "tc-1", toolName: "bash" });
			const decision = ui.approve({ full: "Run bash?" });
			expect(await send("/v1/approval", { toolCallId: "tc-2", decision: "approve" })).toEqual({ status: 409, body: { error: "that approval is not open" } });
			expect(await send("/v1/approval", { toolCallId: "tc-1", decision: "approve" })).toEqual({ status: 200, body: { ok: true } });
			expect(await decision).toBe("once");
			expect(dialogsClosed).toBe(1);
			fire("tool_approval_resolved", { toolCallId: "tc-1" });
			// The keyboard still answers when voice doesn't.
			const typed = ui.approve({ full: "Run bash?" });
			key("session");
			expect(await typed).toBe("session");

			expect(await send("/v1/quit", {})).toEqual({ status: 200, body: { ok: true } });
			await tickUntil(() => shutdowns === 1);
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});
});

// ---- the composer watcher, against omp's editor swap --------------------------------------------

const THEME = { name: "theme" };

/** Stands in for omp's CustomEditor; omp sets `predictions` and `onSubmit` on whatever editor it shows. */
class FakeEditor implements ComposerEditor {
	text = "";
	pendingImages: unknown[] = [];
	predictions?: () => readonly string[] | undefined;
	onSubmit?: (text: string) => unknown;
	constructor(readonly theme: unknown) {}
	getText(): string {
		return this.text;
	}
	/** omp's Enter: clears itself, then hands the trimmed text to `onSubmit`. */
	submit(): void {
		const text = this.text.trim();
		this.text = "";
		this.onSubmit?.(text);
	}
}

/**
 * omp 18.18.5's editor swap, reduced to what the bridge relies on: `setEditorComponent` calls the factory with the
 * TUI (else makes a new CustomEditor), wires `predictions` onto the result and puts it in the editor container.
 */
function fakeOmpUi(onScreen: FakeEditor | undefined, focused?: unknown) {
	const container = { children: onScreen ? [onScreen] : [] };
	const tui = { children: [{ children: [] }, container], getFocused: () => focused };
	let factory: EditorFactory | undefined;
	const omp = {
		prediction: undefined as string[] | undefined,
		calls: 0,
		shown: () => container.children[0],
		tui,
		ui: {
			setEditorComponent(f: EditorFactory | undefined): void {
				omp.calls++;
				const next = f ? f(tui, THEME, "keys") : new FakeEditor(THEME);
				if (!(next instanceof FakeEditor)) throw new Error("not a CustomEditor");
				factory = f;
				next.predictions = () => omp.prediction;
				container.children = [next];
			},
			getEditorComponent: () => factory,
		},
	};
	if (onScreen) onScreen.predictions = () => omp.prediction;
	return omp;
}

async function tickUntil(check: () => boolean): Promise<void> {
	while (!check()) {
		const tick = Promise.withResolvers<void>();
		setImmediate(tick.resolve);
		await tick.promise;
	}
}

describe("watchComposer", () => {
	test("omp gets back the editor already on screen, found in the component tree when not focused", () => {
		const editor = new FakeEditor(THEME);
		const omp = fakeOmpUi(editor, { other: "overlay" });
		const find = watchComposer(omp.ui, FakeEditor);
		expect(omp.shown()).toBe(editor);
		expect(find?.()).toBe(editor);
	});

	test("the focused editor wins over the tree", () => {
		const behind = new FakeEditor(THEME);
		const focused = new FakeEditor(THEME);
		const omp = fakeOmpUi(behind, focused);
		expect(watchComposer(omp.ui, FakeEditor)?.()).toBe(focused);
	});

	test("a later wrapper gets a new editor from the previous factory, else a new CustomEditor", () => {
		const editor = new FakeEditor(THEME);
		const omp = fakeOmpUi(editor);
		watchComposer(omp.ui, FakeEditor);
		const made = omp.ui.getEditorComponent()?.(omp.tui, THEME, "keys");
		expect(made).toBeInstanceOf(FakeEditor);
		expect(made).not.toBe(editor);

		const fromPrev = new FakeEditor(THEME);
		const wrapped = fakeOmpUi(new FakeEditor(THEME));
		wrapped.ui.setEditorComponent(() => fromPrev); // another extension's editor
		const find = watchComposer(wrapped.ui, FakeEditor);
		expect(wrapped.shown()).toBe(fromPrev); // still theirs, not replaced
		expect(find?.()).toBe(fromPrev);
		const again = wrapped.ui.getEditorComponent()?.(wrapped.tui, THEME, "keys");
		expect(again).toBe(fromPrev);
	});

	test("no editor on screen: throws and omp keeps its editor; a UI that never calls the factory: undefined", () => {
		const omp = fakeOmpUi(undefined);
		expect(() => watchComposer(omp.ui, FakeEditor)).toThrow("no composer editor on screen");
		expect(omp.ui.getEditorComponent()).toBeUndefined();

		const rpc = { setEditorComponent: () => {}, getEditorComponent: () => undefined };
		expect(watchComposer(rpc, FakeEditor)).toBeUndefined();
	});
});

describe("voiceForm", () => {
	const setup = () => voiceForm(KIT, "<form>setup</form>")!;

	test("a question per named field: enabled options labelled as the dialog shows them, none for a text field", () => {
		expect(setup().questions).toEqual([
			{ id: "db", question: "Which database?", options: ["SQLite", "Postgres", "Mongo DB"], multi: false, defaults: ["SQLite"], required: false },
			{ id: "auth", question: "Which logins?", options: ["Password", "OAuth", "saml"], multi: true, defaults: ["Password"], required: true },
			{ id: "ttl", question: "Session lifetime (days)", options: [], multi: false, defaults: ["30"], required: false },
		]);
		expect(voiceForm(KIT, "<form>text only</form>")?.questions).toEqual([{ id: "note", question: "Note", options: [], multi: false, defaults: [], required: false }]);
	});

	test("no voice side without a named field, or when two fields share a name", () => {
		expect(voiceForm(KIT, "<form>nothing</form>")).toBeUndefined();
		expect(voiceForm(KIT, "<form>twice</form>")).toBeUndefined();
	});

	test("answers replace their fields' values; hidden inputs and unanswered fields keep theirs", () => {
		const form = setup();
		expect(form.result([{ id: "auth", selected: ["OAuth", "saml"] }]).content).toEqual(answersText({ csrf: "t0k", db: "sqlite", auth: ["oauth", "saml"], ttl: 30 }));
		const all = form.result([
			{ id: "db", selected: ["Mongo DB"] },
			{ id: "auth", selected: [] },
			{ id: "ttl", selected: [], custom: "45" },
		]);
		expect(all.content).toEqual(answersText({ csrf: "t0k", db: "mongo", auth: [], ttl: 45 }));
		// "Other" replaces a single choice.
		expect(form.result([{ id: "db", selected: ["Postgres"], custom: "MySQL" }]).content).toEqual(answersText({ csrf: "t0k", db: "MySQL", auth: ["password"], ttl: 30 }));
	});

	test("the form's own rules refuse answers, naming the question", () => {
		const form = setup();
		expect(form.check([{ id: "auth", selected: [] }])).toBe("Which logins?: Select at least one");
		expect(form.check([{ id: "ttl", selected: [], custom: "soon" }])).toBe("Session lifetime (days): Enter a number");
		expect(form.check([{ id: "auth", selected: ["OAuth"], custom: "SSO" }])).toBe('Which logins? has no "Other" answer');
		const fine = [
			{ id: "db", selected: [], custom: "MySQL" },
			{ id: "auth", selected: ["Password"] },
			{ id: "ttl", selected: [], custom: "7" },
		];
		expect(form.check(fine)).toBeUndefined();
	});

	test("partial answers: unanswered fields keep their presets, and the rules run on every field's final value", () => {
		const form = voiceForm(KIT, "<form>partial</form>")!;
		expect(form.questions.map(q => [q.id, q.defaults, q.required])).toEqual([
			["who", [], true],
			["pw", [], false], // a password's preset is never handed out
			["color", ["Red"], false],
		]);
		expect(form.check([])).toBe("Who?: Required");
		expect(form.check([{ id: "color", selected: ["Green"] }])).toBe("Who?: Required");
		const who = [{ id: "who", selected: [], custom: "Ann" }];
		expect(form.check(who)).toBeUndefined();
		expect(form.result(who).content).toEqual(answersText({ csrf: "t0k", who: "Ann", pw: "hunter2", color: "red" }));
	});
});

// ---- the screen ---------------------------------------------------------------------------------

describe("/v1/screen", () => {
	test("GET: what has the keyboard; the deps' 422 comes back as it is", async () => {
		expect(await call("GET", "/v1/screen")).toEqual({ status: 200, body: SCREEN0 });
		screenNow = new HttpError(422, "this session has no interactive TUI");
		expect(await call("GET", "/v1/screen")).toEqual({ status: 422, body: { error: "this session has no interactive TUI" } });
		expect((await call("DELETE", "/v1/screen")).status).toBe(405);
	});

	test("POST: the request as omp gets it, then the new screen", async () => {
		const reply = await post("/v1/screen", { action: "select", label: "  sonnet 4.6 " });
		expect(reply).toEqual({ status: 200, body: { focus: { kind: "select", title: "after", items: [{ label: "a", selected: true }], index: 0 }, overlays: [] } });
		await post("/v1/screen", { action: "select", index: 0 });
		await post("/v1/screen", { action: "type", text: "son" });
		await post("/v1/screen", { action: "pageDown" });
		expect(screenCalls).toEqual([{ action: "select", label: "sonnet 4.6" }, { action: "select", index: 0 }, { action: "type", text: "son" }, { action: "pageDown" }]);
	});

	test("400 for bad requests; nothing is called", async () => {
		const bad: Array<[unknown, string]> = [
			[{ action: "click" }, `action must be one of ${["up", "down", "pageUp", "pageDown", "select", "enter", "escape", "tab", "backspace", "type"].join(", ")}`],
			[{}, `action must be one of up, down, pageUp, pageDown, select, enter, escape, tab, backspace, type`],
			[{ action: "down", index: 1 }, "only select takes an index or a label"],
			[{ action: "select", index: 1, label: "a" }, "give an index or a label, not both"],
			[{ action: "select", index: -1 }, "index must be a whole number from 0"],
			[{ action: "select", index: 1.5 }, "index must be a whole number from 0"],
			[{ action: "select", label: " " }, "label must be a non-empty string"],
			[{ action: "type" }, "type needs text"],
			[{ action: "type", text: "a\nb" }, "text can't hold control characters (use the key actions)"],
			[{ action: "enter", text: "x" }, "only type takes text"],
		];
		for (const [body, error] of bad) expect({ body, reply: await post("/v1/screen", body) }).toEqual({ body, reply: { status: 400, body: { error } } });
		expect(screenCalls).toEqual([]);
	});

	test("omp's refusals come back as they are", async () => {
		screenRefusal = new HttpError(409, "the input box holds a draft; change it with the input box endpoints");
		expect(await post("/v1/screen", { action: "enter" })).toEqual({ status: 409, body: { error: "the input box holds a draft; change it with the input box endpoints" } });
	});
});

type FakeOption = { label: string; description?: string };
const HINTS = {
	k: "row",
	p: { role: "omp.overlay.hints" },
	key: "hints",
	c: [
		{ k: "row", c: [{ k: "kbd", p: { keys: ["up"] } }, { k: "kbd", p: { keys: ["down"] } }, { k: "text", p: { spans: [{ t: "navigate", s: "muted" }] } }] },
		{ k: "row", c: [{ k: "kbd", p: { keys: ["enter"] } }, { k: "text", p: { spans: [{ t: "select" }] } }] },
		{ k: "row", c: [{ k: "kbd", p: { keys: ["esc"] } }, { k: "text", p: { text: "cancel" } }] },
	],
};

/**
 * omp's HookSelectorComponent, reduced: it describes a card with a list (the highlighted row's key in `selected`),
 * moves with up/down (never onto `wall`), filters as it is typed into, picks on Enter and cancels on Escape.
 */
class FakeSelector {
	nativeRole = "omp.overlay.hook-select";
	at = 0;
	filter = "";
	wall = -1;
	picked: string[] = [];
	cancels = 0;
	constructor(
		readonly title: string,
		readonly options: FakeOption[],
	) {}
	get rows(): Array<{ o: FakeOption; i: number }> {
		return this.options.map((o, i) => ({ o, i })).filter(r => r.o.label.toLowerCase().includes(this.filter.toLowerCase()));
	}
	describe(): unknown {
		const rows = this.rows;
		const list = {
			k: "list",
			key: "list",
			p: { selected: rows[this.at] ? String(rows[this.at].i) : null, ...(this.filter ? { filter: this.filter } : {}) },
			c: [
				...rows.map(r => ({ k: "item", key: String(r.i), p: { label: [{ t: `\x1b[1m${r.o.label}\x1b[0m` }], ...(r.o.description ? { detail: [{ t: r.o.description, s: "muted" }] } : {}) } })),
				{ k: "rule", key: "sep" },
			],
		};
		return { k: "card", p: { role: this.nativeRole, head: this.title }, c: [list, HINTS] };
	}
	handleInput(data: string): void {
		const move = (to: number) => {
			if (to >= 0 && to < this.rows.length && to !== this.wall) this.at = to;
		};
		if (data === SCREEN_KEYS.up) move(this.at - 1);
		else if (data === SCREEN_KEYS.down) move(this.at + 1);
		else if (data === SCREEN_KEYS.enter) this.picked.push(this.rows[this.at].o.label);
		else if (data === SCREEN_KEYS.escape) this.cancels++;
		else if (data === SCREEN_KEYS.backspace) this.filter = this.filter.slice(0, -1);
		else if (data.length === 1 && data >= " ") {
			this.filter += data;
			this.at = 0;
		}
	}
	render(): string[] {
		return [this.title, ...this.rows.map(r => r.o.label)];
	}
}

const MODELS: FakeOption[] = [
	{ label: "Claude Haiku 4.5", description: "anthropic" },
	{ label: "Claude Sonnet 4.5", description: "anthropic" },
	{ label: "Claude Sonnet 4.6", description: "anthropic" },
	{ label: "Claude Opus 5", description: "anthropic" },
];

/** omp's TUI, reduced: the focused component, the overlay stack and the debug-server input path. */
function fakeTui(focused: unknown, overlayStack: ScreenTui["overlayStack"] = []) {
	const tui = {
		focused,
		injected: [] as string[],
		overlayStack,
		terminal: { columns: 80, rows: 24 },
		getFocused: () => tui.focused,
		injectDebugInput(data: string): void {
			tui.injected.push(data);
			const f = tui.focused;
			if (f && typeof f === "object" && "handleInput" in f && typeof f.handleInput === "function") f.handleInput(data);
		},
	};
	return tui;
}

const control = (tui: ScreenTui, composer: unknown = undefined, draft = false, dialog: string | null = null): ScreenControl => ({ tui, composer, draft, dialog, settle: async () => {} });

describe("screen: reading omp's TUI", () => {
	test("a selector: title, rows (labels without escapes), highlight, filter, hint, role", () => {
		const picker = new FakeSelector("Switch model", MODELS);
		picker.at = 2;
		expect(readScreen(fakeTui(picker), undefined)).toEqual({
			focus: {
				kind: "select",
				title: "Switch model",
				items: [
					{ label: "Claude Haiku 4.5", description: "anthropic" },
					{ label: "Claude Sonnet 4.5", description: "anthropic" },
					{ label: "Claude Sonnet 4.6", description: "anthropic", selected: true },
					{ label: "Claude Opus 5", description: "anthropic" },
				],
				index: 2,
				component: "omp.overlay.hook-select",
			},
			overlays: [],
			hint: "up/down navigate · enter select · esc cancel",
		});
		picker.filter = "opus";
		picker.at = 0;
		expect(readScreen(fakeTui(picker), undefined).focus).toMatchObject({ items: [{ label: "Claude Opus 5" }], index: 0, text: "opus" });
	});

	test("the composer is the editor with its text; Yes/No is a confirm; a text question is an input", () => {
		const editor = new FakeEditor(THEME);
		editor.text = "half a thought";
		expect(readScreen(fakeTui(editor), editor).focus).toEqual({ kind: "editor", text: "half a thought", component: "FakeEditor" });

		const confirm = new FakeSelector("Delete the branch?", [{ label: "Yes" }, { label: "No" }]);
		expect(readScreen(fakeTui(confirm), editor).focus).toMatchObject({ kind: "confirm", title: "Delete the branch?", items: [{ label: "Yes", selected: true }, { label: "No" }] });

		// omp's HookInputComponent: a column whose title is a text node, the field a component describing an input.
		const field = { describe: () => ({ k: "input", p: { text: "voice-test", cursor: 10 } }) };
		const question = {
			nativeRole: "omp.overlay.hook-input",
			describe: () => ({
				k: "col",
				p: { role: "omp.overlay.hook-input" },
				c: [
					{ k: "col", key: "head", c: [{ k: "text", key: "title", p: { role: "omp.overlay.hook-input.title", spans: [{ t: "Session name?" }] } }] },
					{ k: "col", key: "field", c: [field] },
				],
			}),
			render: () => ["Session name?", "> voice-test"],
		};
		expect(readScreen(fakeTui(question), editor).focus).toEqual({
			kind: "input",
			title: "Session name?",
			text: "voice-test",
			component: "omp.overlay.hook-input",
			lines: ["Session name?", "> voice-test"],
		});
	});

	test("forms, panels and components that describe nothing: their rendered lines; hidden overlays are left out", () => {
		const form = {
			describe: () => ({ k: "card", p: { role: "omp.ask.form", head: "Setup" }, c: [] }),
			data: () => ({}),
			debugState: () => ({ page: 0, pages: 1, focus: "color=red" }),
			render: () => ["Setup", "  Color: (•) Red ( ) Green"],
		};
		expect(describeComponent(form, undefined, 80).view).toEqual({ kind: "form", title: "Setup", text: "color=red", component: "omp.ask.form", lines: ["Setup", "  Color: (•) Red ( ) Green"] });
		// omp 18.18.5's ask editor: its body sits in a list of one stack; the question's options are the rows.
		const option = (key: string, label: string) => ({ k: "item", key, p: { label: [{ t: label }], role: "omp.ask.option" } });
		const ask = {
			describe: () => ({
				k: "stack",
				p: { role: "omp.editor.ask" },
				c: [
					{
						k: "list",
						key: "body0",
						p: { role: "omp.ask.options" },
						c: [{ k: "stack", p: { role: "omp.ask.form" }, c: [{ k: "list", key: "f0", p: { selected: "o1", role: "omp.ask.options" }, c: [option("o0", "Red"), option("o1", "Blue")] }] }],
					},
				],
			}),
			data: () => ({}),
			debugState: () => ({ focus: "color=Blue" }),
			render: () => ["Pick a color", "  Red", "> Blue"],
		};
		expect(describeComponent(ask, undefined, 80).view).toEqual({
			kind: "form",
			items: [{ label: "Red" }, { label: "Blue", selected: true }],
			index: 1,
			text: "color=Blue",
			component: "omp.editor.ask",
			lines: ["Pick a color", "  Red", "> Blue"],
		});
		const hotkeys = { describe: () => ({ k: "card", p: { role: "omp.overlay.hotkeys", head: "Keyboard shortcuts" }, c: [{ k: "text", p: { text: "…" } }] }), render: () => ["Keyboard shortcuts"] };
		class ContextViewer {
			render(): string[] {
				return ["\x1b[1mContext\x1b[0m   ", "", "", "  System prompt  4.1k", ""];
			}
		}
		const tui = fakeTui(new ContextViewer(), [
			{ component: hotkeys },
			{ component: new FakeSelector("hidden", MODELS), hidden: true },
			{ component: new FakeSelector("too small", MODELS), options: { visible: () => false } },
			{ component: new ContextViewer() },
		]);
		const screen = readScreen(tui, undefined);
		expect(screen.focus).toEqual({ kind: "other", component: "ContextViewer", lines: ["Context", "", "  System prompt  4.1k"] });
		expect(screen.overlays).toEqual([
			{ kind: "panel", title: "Keyboard shortcuts", component: "omp.overlay.hotkeys", lines: ["Keyboard shortcuts"] },
			{ kind: "other", component: "ContextViewer", lines: ["Context", "", "  System prompt  4.1k"] },
		]);
		expect(readScreen(fakeTui(undefined), undefined)).toEqual({ focus: null, overlays: [] });
	});
});

describe("screen: operating omp's TUI", () => {
	test("keys go through omp's input path as its debug server sends them", async () => {
		const picker = new FakeSelector("Switch model", MODELS);
		const tui = fakeTui(picker);
		for (const action of ["down", "down", "up", "pageDown", "pageUp", "tab", "escape"] as const) await operateScreen(control(tui), { action });
		expect(tui.injected).toEqual(["\x1b[B", "\x1b[B", "\x1b[A", "\x1b[6~", "\x1b[5~", "\t", "\x1b"]);
		expect([picker.at, picker.cancels]).toEqual([1, 1]);
		const after = await operateScreen(control(tui), { action: "type", text: "opü" });
		expect(tui.injected.slice(-3)).toEqual(["o", "p", "ü"]);
		expect(after.focus?.text).toBe("opü");
		await operateScreen(control(tui), { action: "backspace" });
		expect(picker.filter).toBe("op");
	});

	test("select: a label moves the highlight there and presses Enter; an index too; none takes the highlighted row", async () => {
		const picker = new FakeSelector("Switch model", MODELS);
		const tui = fakeTui(picker);
		await operateScreen(control(tui), { action: "select", label: "sonnet 4.6" });
		expect(tui.injected).toEqual(["\x1b[B", "\x1b[B", "\r"]);
		expect(picker.picked).toEqual(["Claude Sonnet 4.6"]);
		await operateScreen(control(tui), { action: "select", index: 0 });
		expect(tui.injected.slice(3)).toEqual(["\x1b[A", "\x1b[A", "\r"]);
		await operateScreen(control(tui), { action: "select" });
		expect(picker.picked).toEqual(["Claude Sonnet 4.6", "Claude Haiku 4.5", "Claude Haiku 4.5"]);
	});

	test("select refuses what it can't pick: ambiguous or unknown labels, rows past the end, a row it can't reach", async () => {
		const picker = new FakeSelector("Switch model", MODELS);
		const tui = fakeTui(picker);
		const refused = async (request: ScreenRequest) => {
			try {
				await operateScreen(control(tui), request);
			} catch (e) {
				return e instanceof HttpError ? [e.status, e.message] : e;
			}
			return "picked";
		};
		expect(await refused({ action: "select", label: "sonnet" })).toEqual([400, 'several rows match "sonnet": Claude Sonnet 4.5, Claude Sonnet 4.6']);
		expect(await refused({ action: "select", label: "gpt 5" })).toEqual([400, 'no row matches "gpt 5"']);
		expect(await refused({ action: "select", label: "claud opsu" })).toEqual([400, 'no row matches "claud opsu"; close ones: Claude Opus 5']);
		expect(await refused({ action: "select", index: 4 })).toEqual([400, "there are 4 rows"]);
		picker.wall = 2;
		expect(await refused({ action: "select", label: "Opus" })).toEqual([409, 'omp didn\'t move to "Claude Opus 5"']);
		expect(picker.picked).toEqual([]);
		expect(await refused({ action: "select", label: "anything" })).toEqual([400, 'no row matches "anything"']);
		const panel = { describe: () => ({ k: "card", p: { head: "Usage" }, c: [] }), handleInput: () => {} };
		expect(await (async () => {
			try {
				await operateScreen(control(fakeTui(panel)), { action: "select" });
			} catch (e) {
				return (e as HttpError).message;
			}
		})()).toBe("there is nothing to select here");
	});

	test("a draft is never sent or changed: the composer takes only paging, and nothing takes typing", async () => {
		const editor = new FakeEditor(THEME);
		const tui = fakeTui(editor);
		const status = async (ctl: ScreenControl, request: ScreenRequest) => {
			try {
				await operateScreen(ctl, request);
				return 200;
			} catch (e) {
				return (e as HttpError).status;
			}
		};
		for (const action of ["enter", "up", "down", "tab", "backspace", "escape", "select"] as const) expect({ action, status: await status(control(tui, editor, true), { action }) }).toEqual({ action, status: 409 });
		expect(await status(control(tui, editor, true), { action: "type", text: "x" })).toBe(409);
		expect(await status(control(tui, editor, true), { action: "pageUp" })).toBe(200);
		expect(tui.injected).toEqual(["\x1b[5~"]);
		// An empty composer takes no keys either: Escape there stops a working turn.
		for (const action of ["escape", "enter", "up"] as const) expect(await status(control(tui, editor, false), { action })).toBe(409);
		expect(tui.injected).toEqual(["\x1b[5~"]);
		// A dialog over a draft: keys go to it, typing doesn't (omp passes it on to the draft).
		const picker = new FakeSelector("Switch model", MODELS);
		tui.focused = picker;
		expect(await status(control(tui, editor, true), { action: "type", text: "x" })).toBe(409);
		expect(await status(control(tui, editor, true), { action: "backspace" })).toBe(409);
		expect(await status(control(tui, editor, true), { action: "down" })).toBe(200);
		// Nothing focused.
		tui.focused = undefined;
		expect(await status(control(tui, editor, false), { action: "down" })).toBe(409);
	});

	test("an open dialog, an empty filter and a changed list refuse; resolve says the row without choosing it", async () => {
		const picker = new FakeSelector("Switch model", MODELS);
		const tui = fakeTui(picker);
		const fail = async (ctl: ScreenControl, request: ScreenRequest) => {
			try {
				await operateScreen(ctl, request);
				return "done";
			} catch (e) {
				return `${(e as HttpError).status} ${(e as HttpError).message}`;
			}
		};
		// A question, plan review or approval open: every action, even Escape and paging.
		for (const action of ["escape", "pageDown", "select"] as const) {
			expect(await fail(control(tui, undefined, false, "an approval"), { action })).toBe("409 omp has an approval open; answer it by voice");
		}
		expect(openDialog({ ask: null, planReview: null, approvals: [{ toolCallId: "t", toolName: "bash" }] })).toBe("an approval");
		expect(openDialog({ ask: null, planReview: null, approvals: [] })).toBeNull();
		// Backspace with nothing typed in the filter (/resume deletes the highlighted session on it).
		expect(await fail(control(tui), { action: "backspace" })).toBe("409 the list's filter is empty, and Backspace there can delete the highlighted row");
		expect(tui.injected).toEqual([]);
		// resolve: the row select would choose, nothing pressed.
		expect(await operateScreen(control(tui), { action: "select", label: "sonnet 4.6", resolve: true })).toEqual({ index: 2, label: "Claude Sonnet 4.6", description: "anthropic" });
		expect(tui.injected).toEqual([]);
		// expect: only that row; another one there now is refused.
		expect(await fail(control(tui), { action: "select", index: 2, expect: { index: 2, label: "Claude Opus 5" } })).toBe("409 the list changed; say it again");
		expect(tui.injected).toEqual([]);
		await operateScreen(control(tui), { action: "select", index: 2, expect: { index: 2, label: "Claude Sonnet 4.6" } });
		expect(picker.picked).toEqual(["Claude Sonnet 4.6"]);
	});

	test("a yes/no question nested in another overlay reads as a confirm with its question", () => {
		const sessions = {
			describe: () => ({
				k: "panel",
				p: { role: "omp.overlay.sessions", title: "Resume Session" },
				c: [
					{ k: "list", p: { selected: "a" }, c: [{ k: "item", key: "a", p: { label: "old work" } }] },
					{
						k: "stack",
						c: [
							{ k: "text", p: { text: "Delete session? This removes the session file." } },
							{ k: "list", p: { selected: "y" }, c: [{ k: "item", key: "y", p: { label: "Yes" } }, { k: "item", key: "n", p: { label: "No" } }] },
						],
					},
				],
			}),
		};
		const { view } = describeComponent(sessions, undefined, 100);
		expect(view.kind).toBe("confirm");
		expect(view.title).toBe("Delete session? This removes the session file.");
		expect(view.text).toBe("Delete session? This removes the session file.");
		expect(view.items).toEqual([{ label: "Yes", selected: true }, { label: "No" }]);
		expect(view.index).toBe(0);
	});

	test("without omp's debug input path, keys go to the focused component's handleInput", async () => {
		const picker = new FakeSelector("Switch model", MODELS);
		let renders = 0;
		const tui: ScreenTui = { getFocused: () => picker, requestRender: () => renders++ };
		await operateScreen(control(tui), { action: "select", label: "opus" });
		expect(renders).toBe(4);
		expect(picker.picked).toEqual(["Claude Opus 5"]);
	});

	test("matchLabel: equal, contained, word starts; digits must agree; the description counts when the query names it", () => {
		const items = [{ label: "GPT-5" }, { label: "GPT-5 mini" }, { label: "Claude Sonnet 4.6", description: "anthropic" }, { label: "Claude Sonnet 4.6", description: "openrouter" }];
		expect(matchLabel(items, "gpt 5")).toBe(0);
		expect(matchLabel(items, "gpt-5 mini")).toBe(1);
		expect(matchLabel(items, "son 4.6 openrouter")).toBe(3);
		expect(matchLabel(items, "sonnet 4.5")).toBe('no row matches "sonnet 4.5"');
		expect(matchLabel(items, "sonnet")).toBe('several rows match "sonnet": Claude Sonnet 4.6, Claude Sonnet 4.6');
		// A shorter label containing the query doesn't win by being short.
		expect(matchLabel(items, "gpt")).toBe('several rows match "gpt": GPT-5, GPT-5 mini');
		// Status glyphs (omp marks the current model with an icon) don't spoil an exact match.
		expect(matchLabel([{ label: "anthropic/claude-haiku-4-5 \uf111" }, { label: "anthropic/claude-haiku-4-5-thinking" }], "anthropic/claude-haiku-4-5")).toBe(0);
	});
});

describe("screen through the extension (fake omp)", () => {
	test("the TUI the editor factory gets is read and operated; no TUI is 422", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (name, handler) => {
				handlers.set(name, handler);
			},
			sendUserMessage: () => undefined,
		};
		const editor = new FakeEditor(THEME);
		const omp = fakeOmpUi(editor);
		let focus: unknown = editor;
		const injected: string[] = [];
		Object.assign(omp.tui, {
			getFocused: () => focus,
			overlayStack: [] as unknown[],
			terminal: { columns: 80, rows: 24 },
			injectDebugInput: (data: string) => {
				injected.push(data);
				if (focus instanceof FakeSelector) focus.handleInput(data);
			},
		});
		const ui = { ...omp.ui, getEditorText: () => editor.text };
		const ctx = { agent: { kind: "main" }, mode: "tui", hasUI: true as boolean, cwd: dir, isIdle: () => true, ui };
		const fire = (name: string, event: unknown = {}) => handlers.get(name)?.(event, ctx);
		try {
			rogerrogerBridge(pi, async () => ({ CustomEditor: FakeEditor }));
			fire("session_start");
			let name: string | undefined;
			await tickUntil(() => {
				name = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
				return name !== undefined && omp.ui.getEditorComponent() !== undefined;
			});
			const session = JSON.parse(readFileSync(join(dir, name ?? ""), "utf8")) as { port: number; token: string };
			const auth = { port: session.port, auth: `Bearer ${session.token}` };
			const get = async () => await call("GET", "/v1/screen", auth);
			const send = async (body: unknown) => await call("POST", "/v1/screen", { ...auth, body: JSON.stringify(body) });

			expect(await get()).toEqual({ status: 200, body: { focus: { kind: "editor", text: "", component: "FakeEditor" }, overlays: [] } });
			// /switch's picker takes the focus; voice picks a model by name.
			const picker = new FakeSelector("Switch model", MODELS);
			focus = picker;
			const reply = await send({ action: "select", label: "opus" });
			expect(reply.status).toBe(200);
			expect(picker.picked).toEqual(["Claude Opus 5"]);
			expect(injected).toEqual(["\x1b[B", "\x1b[B", "\x1b[B", "\r"]);
			// A draft in the input box: the editor refuses Enter, and nothing takes typing.
			editor.text = "half a thought";
			expect((await send({ action: "type", text: "x" })).status).toBe(409);
			focus = editor;
			expect(await send({ action: "enter" })).toEqual({ status: 409, body: { error: "the input box has the keyboard; change it with the input box endpoints" } });
			expect(editor.text).toBe("half a thought");
			// Not the interactive TUI any more.
			ctx.hasUI = false;
			expect(await get()).toEqual({ status: 422, body: { error: "this session has no interactive TUI" } });
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});
});

const item = (index: number, text: string, kind: QueueItem["kind"] = "followUp", images = 0): QueueItem => ({ index, text, kind, images });

describe("/v1/queue", () => {
	test("GET: the waiting prompts", async () => {
		expect(await call("GET", "/v1/queue")).toEqual({ status: 200, body: { items: [] } });
		queueItems = [item(0, "stop that", "steer"), item(1, "run the tests", "followUp", 1)];
		expect(await call("GET", "/v1/queue")).toEqual({ status: 200, body: { items: queueItems } });
	});

	test("remove: the item at index when its text matches, then the queue after", async () => {
		queueItems = [item(0, "run the tests"), item(1, "commit it")];
		expect(await post("/v1/queue", { action: "remove", index: 0, text: "run the tests" })).toEqual({ status: 200, body: { items: [item(0, "commit it")] } });
		expect(queueCalls).toEqual(["remove 0 run the tests"]);
	});

	test("remove: 409 when the queue changed (another text there, or nothing); nothing is removed", async () => {
		queueItems = [item(0, "run the tests"), item(1, "commit it")];
		expect(await post("/v1/queue", { action: "remove", index: 0, text: "commit it" })).toEqual({ status: 409, body: { error: "the queue changed" } });
		expect((await post("/v1/queue", { action: "remove", index: 2, text: "commit it" })).status).toBe(409);
		expect(queueItems.map(i => i.text)).toEqual(["run the tests", "commit it"]);
	});

	test("clear: drops them all, then the empty queue", async () => {
		queueItems = [item(0, "a", "steer"), item(1, "b")];
		expect(await post("/v1/queue", { action: "clear" })).toEqual({ status: 200, body: { items: [] } });
		expect(queueCalls).toEqual(["clear"]);
	});

	test("400 for bad requests; nothing is called", async () => {
		const bad: Array<[unknown, string]> = [
			[{}, 'action must be "remove" or "clear"'],
			[{ action: "pop" }, 'action must be "remove" or "clear"'],
			[{ action: "remove", text: "a" }, "index must be a whole number from 0"],
			[{ action: "remove", index: -1, text: "a" }, "index must be a whole number from 0"],
			[{ action: "remove", index: 1.5, text: "a" }, "index must be a whole number from 0"],
			[{ action: "remove", index: "0", text: "a" }, "index must be a whole number from 0"],
			[{ action: "remove", index: 0 }, "remove needs the item's text"],
			[{ action: "clear", index: 0 }, "clear takes no index or text"],
			[{ action: "clear", text: "a" }, "clear takes no index or text"],
			[["clear"], "body must be a JSON object"],
		];
		for (const [body, error] of bad) expect({ body, reply: await post("/v1/queue", body) }).toEqual({ body, reply: { status: 400, body: { error } } });
		expect(queueCalls).toEqual([]);
	});

	test("422 when this session's queue can't be reached; 405 for other methods; auth applies", async () => {
		queueRefusal = new HttpError(422, "this session's prompt queue can't be reached (not the interactive TUI)");
		const refused = { status: 422, body: { error: "this session's prompt queue can't be reached (not the interactive TUI)" } };
		expect(await call("GET", "/v1/queue")).toEqual(refused);
		expect(await post("/v1/queue", { action: "clear" })).toEqual(refused);
		expect((await call("DELETE", "/v1/queue")).status).toBe(405);
		expect((await call("GET", "/v1/queue", { auth: null })).status).toBe(401);
		expect((await call("GET", "/v1/queue", { origin: "https://example.com" })).status).toBe(403);
		expect((await call("POST", "/v1/queue", { body: JSON.stringify({ action: "clear" }), contentType: "text/plain" })).status).toBe(415);
	});
});

type FakeMessage = { role: string; content: unknown; attribution?: string; display?: boolean; customType?: string };
const userMsg = (text: string, images = 0): FakeMessage => ({
	role: "user",
	content: [{ type: "text", text }, ...Array.from({ length: images }, () => ({ type: "image", data: "aGk=", mimeType: "image/png" }))],
});
/** A message omp queues for itself (an extension's or the agent's): never shown, never the user's to remove. */
const internal = (): FakeMessage => ({ role: "custom", customType: "reminder", attribution: "agent", display: false, content: "internal" });
const isUser = (m: FakeMessage): boolean => m.attribution !== "agent" && m.role === "user";
const textOf = (m: FakeMessage): string => (Array.isArray(m.content) ? (m.content.find(p => p.type === "text")?.text ?? "") : String(m.content));

/** omp 18.18.5's AgentSession queue, reduced to what the bridge uses (`session/agent-session.ts`). */
class FakeQueueSession implements QueueSession {
	live: FakeMessage[] = [];
	steering: FakeMessage[] = [];
	followUp: FakeMessage[] = [];
	removals: Array<[string, string]> = [];
	agent = {
		peekLiveSteeredMessages: () => this.live,
		peekSteeringQueue: () => this.steering,
		peekFollowUpQueue: () => this.followUp,
	};
	getQueuedMessages() {
		const live = this.live.filter(isUser).map(textOf);
		return { steering: [...live, ...this.steering.filter(isUser).map(textOf)], followUp: this.followUp.filter(isUser).map(textOf), liveSteered: live.length };
	}
	removeQueuedMessage(text: string, kind: "steering" | "followUp"): boolean {
		this.removals.push([kind, text]);
		const list = kind === "steering" ? this.steering : this.followUp;
		const at = list.findIndex(m => isUser(m) && textOf(m) === text);
		if (at < 0) return false;
		list.splice(at, 1);
		return true;
	}
	/** omp's exact removal: that message object, wherever it waits; absent in a test that takes it away. */
	withdrawQueuedMessage?: (message: unknown) => boolean = message => {
		for (const list of [this.steering, this.followUp]) {
			const at = list.indexOf(message as FakeMessage);
			if (at < 0) continue;
			this.removals.push(["withdraw", textOf(list[at])]);
			list.splice(at, 1);
			return true;
		}
		return false;
	};
	clearQueue(): void {
		this.steering = this.steering.filter(m => !isUser(m));
		this.followUp = this.followUp.filter(m => !isUser(m));
	}
}

function fakeQueueHost() {
	const session = new FakeQueueSession();
	const host = {
		session,
		compactionQueuedMessages: [] as Array<{ text: string; mode: string; images?: unknown[] }>,
		redraws: 0,
		updatePendingMessagesDisplay(): void {
			host.redraws++;
		},
	};
	return host;
}

describe("queue helpers", () => {
	test("readQueue: steers (the live one first), then follow-ups, each with the prompts the TUI holds during compaction; omp's own messages left out", () => {
		const host = fakeQueueHost();
		host.session.live = [userMsg("already steering")];
		host.session.steering = [internal(), userMsg("stop that")];
		host.session.followUp = [userMsg("look at this", 2), internal(), userMsg("then commit")];
		host.compactionQueuedMessages = [
			{ text: "held follow-up", mode: "followUp", images: ["img"] },
			{ text: "held steer", mode: "steer" },
		];
		expect(readQueue(host)).toEqual([
			item(0, "already steering", "steer"),
			item(1, "stop that", "steer"),
			item(2, "held steer", "steer"),
			item(3, "look at this", "followUp", 2),
			item(4, "then commit", "followUp"),
			item(5, "held follow-up", "followUp", 1),
		]);
		expect(readQueue(fakeQueueHost())).toEqual([]);
	});

	test("readQueue: image counts only when omp's texts line up with its messages", () => {
		const host = fakeQueueHost();
		host.session.followUp = [userMsg("look", 1)];
		host.session.getQueuedMessages = () => ({ followUp: ["look", "ghost"] });
		expect(readQueue(host)).toEqual([item(0, "look"), item(1, "ghost")]);
	});

	test("removeQueued: omp's withdraw of exactly that message; only that one goes", () => {
		const host = fakeQueueHost();
		host.session.steering = [userMsg("stop that")];
		host.session.followUp = [userMsg("run the tests"), userMsg("commit it")];
		expect(removeQueued(host, 2, "commit it")).toBe(true);
		expect(removeQueued(host, 0, "stop that")).toBe(true);
		expect(host.session.removals).toEqual([
			["withdraw", "commit it"],
			["withdraw", "stop that"],
		]);
		expect(readQueue(host)).toEqual([item(0, "run the tests")]);
	});

	test("removeQueued: of two identical prompts, the one at index goes, never the one before it", () => {
		const host = fakeQueueHost();
		host.session.followUp = [userMsg("run the tests"), userMsg("run the tests", 1)];
		expect(removeQueued(host, 1, "run the tests")).toBe(true);
		expect(readQueue(host)).toEqual([item(0, "run the tests", "followUp", 0)]);
		host.session.followUp = [userMsg("run the tests"), userMsg("run the tests", 1)];
		expect(removeQueued(host, 0, "run the tests")).toBe(true);
		expect(readQueue(host)).toEqual([item(0, "run the tests", "followUp", 1)]);
		// Two identical steers: the same.
		host.session.followUp = [];
		host.session.steering = [userMsg("stop", 1), userMsg("stop")];
		expect(removeQueued(host, 1, "stop")).toBe(true);
		expect(readQueue(host)).toEqual([item(0, "stop", "steer", 1)]);
	});

	test("removeQueued without omp's withdraw: by text, refused when an earlier prompt of that kind has the same text", () => {
		const host = fakeQueueHost();
		host.session.withdrawQueuedMessage = undefined;
		host.session.steering = [userMsg("run the tests")];
		host.session.followUp = [userMsg("run the tests"), userMsg("run the tests", 1)];
		const twin = "an earlier queued prompt has the same text; remove that one first";
		expect(removeQueued(host, 2, "run the tests")).toBe(twin);
		expect(host.session.removals).toEqual([]);
		// The first of its kind: removing by text takes exactly it (an identical steer is another kind).
		expect(removeQueued(host, 1, "run the tests")).toBe(true);
		expect(host.session.removals).toEqual([["followUp", "run the tests"]]);
		expect(readQueue(host)).toEqual([item(0, "run the tests", "steer"), item(1, "run the tests", "followUp", 1)]);
		// Lists that don't line up give no message object: the same rule.
		const misaligned = fakeQueueHost();
		misaligned.session.followUp = [userMsg("a"), userMsg("a")];
		misaligned.session.getQueuedMessages = () => ({ followUp: ["a", "a", "ghost"] });
		expect(removeQueued(misaligned, 1, "a")).toBe(twin);
		expect(misaligned.session.removals).toEqual([]);
	});

	test("removeQueued: refuses a changed queue and a steer already going to the model; omp's false is a changed queue", () => {
		const host = fakeQueueHost();
		host.session.live = [userMsg("already steering")];
		host.session.followUp = [userMsg("run the tests")];
		expect(removeQueued(host, 1, "commit it")).toBe("the queue changed");
		expect(removeQueued(host, 2, "run the tests")).toBe("the queue changed");
		expect(removeQueued(host, 0, "already steering")).toBe("that prompt is already on its way to the model");
		expect(host.session.removals).toEqual([]);
		host.session.withdrawQueuedMessage = () => false; // delivered in the meantime
		expect(removeQueued(host, 1, "run the tests")).toBe("the queue changed");
		host.session.withdrawQueuedMessage = undefined;
		host.session.removeQueuedMessage = () => false;
		expect(removeQueued(host, 1, "run the tests")).toBe("the queue changed");
	});

	test("removeQueued: a prompt held during compaction leaves the TUI's list, which is redrawn", () => {
		const host = fakeQueueHost();
		host.compactionQueuedMessages = [
			{ text: "first", mode: "followUp" },
			{ text: "second", mode: "followUp" },
		];
		expect(removeQueued(host, 1, "second")).toBe(true);
		expect(host.compactionQueuedMessages).toEqual([{ text: "first", mode: "followUp" }]);
		expect(host.redraws).toBe(1);
	});

	test("an omp without removal or clearing: 422", () => {
		const host = fakeQueueHost();
		host.session.followUp = [userMsg("run the tests")];
		const bare: QueueHost = { session: { getQueuedMessages: () => host.session.getQueuedMessages() } };
		const status = (fn: () => unknown) => {
			try {
				fn();
			} catch (err) {
				return err instanceof HttpError ? err.status : "not an HttpError";
			}
			return "no error";
		};
		expect(status(() => removeQueued(bare, 0, "run the tests"))).toBe(422);
		expect(status(() => clearQueued(bare))).toBe(422);
	});

	test("clearQueued: every waiting prompt goes; a live steer and omp's own messages stay", () => {
		const host = fakeQueueHost();
		host.session.live = [userMsg("already steering")];
		host.session.steering = [userMsg("stop that"), internal()];
		host.session.followUp = [userMsg("run the tests")];
		host.compactionQueuedMessages = [{ text: "held", mode: "steer" }];
		clearQueued(host);
		expect(readQueue(host)).toEqual([item(0, "already steering", "steer")]);
		expect(host.session.steering).toEqual([internal()]);
		expect(host.redraws).toBe(1);
		clearQueued(host);
		expect(host.redraws).toBe(1); // nothing held: no redraw
	});

	test("findQueueHost: the mode a TUI component keeps, anywhere in the tree; none in other trees", () => {
		const host = fakeQueueHost();
		const loop: { children: unknown[] } = { children: [] };
		loop.children.push(loop);
		const tui = { children: [loop, { mode: "plain" }, { children: [{ mode: { session: {} } }, { children: [{ mode: host }] }] }] };
		expect(findQueueHost(tui)).toBe(host);
		expect(findQueueHost({ children: [loop, { mode: "plain" }] })).toBeUndefined();
		expect(findQueueHost(undefined)).toBeUndefined();
	});
});

describe("queue through the extension (fake omp)", () => {
	test("the queue of the mode found in the TUI is read, edited and cleared; without the TUI it is 422", async () => {
		const dir = mkdtempSync(join(tmpdir(), "roger-bridge-"));
		const saved = process.env.ROGERROGER_SESSIONS_DIR;
		process.env.ROGERROGER_SESSIONS_DIR = dir;
		const handlers = new Map<string, Parameters<Pi["on"]>[1]>();
		const pi: Pi = {
			on: (name, handler) => {
				handlers.set(name, handler);
			},
			sendUserMessage: () => undefined,
		};
		const editor = new FakeEditor(THEME);
		const omp = fakeOmpUi(editor);
		const host = fakeQueueHost();
		host.session.followUp = [userMsg("run the tests"), userMsg("commit it")];
		// omp's status row above the input box keeps the interactive mode in `mode`.
		omp.tui.children.push({ children: [{ mode: host, children: [] }] });
		const ui = { ...omp.ui, getEditorText: () => editor.text };
		const ctx = { agent: { kind: "main" }, mode: "tui", hasUI: true as boolean, cwd: dir, isIdle: () => false, ui };
		const fire = (name: string, event: unknown = {}) => handlers.get(name)?.(event, ctx);
		try {
			rogerrogerBridge(pi, async () => ({ CustomEditor: FakeEditor }));
			fire("session_start");
			let name: string | undefined;
			await tickUntil(() => {
				name = readdirSync(dir).find(n => n.startsWith(`${process.pid}-`) && n.endsWith(".json"));
				return name !== undefined && omp.ui.getEditorComponent() !== undefined;
			});
			const session = JSON.parse(readFileSync(join(dir, name ?? ""), "utf8")) as { port: number; token: string };
			const auth = { port: session.port, auth: `Bearer ${session.token}` };
			const send = async (body: unknown) => await call("POST", "/v1/queue", { ...auth, body: JSON.stringify(body) });

			expect(await call("GET", "/v1/queue", auth)).toEqual({ status: 200, body: { items: [item(0, "run the tests"), item(1, "commit it")] } });
			editor.text = "half a thought";
			expect(await send({ action: "remove", index: 0, text: "run the tests" })).toEqual({ status: 200, body: { items: [item(0, "commit it")] } });
			expect(await send({ action: "remove", index: 0, text: "run the tests" })).toEqual({ status: 409, body: { error: "the queue changed" } });
			expect(await send({ action: "clear" })).toEqual({ status: 200, body: { items: [] } });
			expect(editor.text).toBe("half a thought"); // the input box is never touched
			ctx.hasUI = false;
			expect(await call("GET", "/v1/queue", auth)).toEqual({ status: 422, body: { error: "this session's prompt queue can't be reached (not the interactive TUI)" } });
		} finally {
			fire("session_shutdown");
			if (saved === undefined) delete process.env.ROGERROGER_SESSIONS_DIR;
			else process.env.ROGERROGER_SESSIONS_DIR = saved;
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
