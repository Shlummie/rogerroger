/**
 * Roger Roger bridge: an omp extension that lets the Roger Roger app put spoken prompts
 * into this session over HTTP on 127.0.0.1, and answer omp's dialogs by voice. No keystrokes, no
 * focus or window changes. Protocol v1. Node built-ins only.
 *
 * Installed by Roger Roger into `<profile agent dir>/extensions/`. Each interactive main session
 * listens on 127.0.0.1 on a random port and writes
 *   %LOCALAPPDATA%\rogerroger\omp-sessions\<pid>-<port>.json  ($ROGERROGER_SESSIONS_DIR\ when set)
 *   { protocol, bridgeVersion, port, token, pid, sessionId, cwd, folder, title, profile, started }
 * The file is removed when the session shuts down or the process exits.
 *
 * Every request needs `Authorization: Bearer <token>` (else 401). A request with an `Origin` header,
 * or with a `Host` other than `127.0.0.1:<port>`, gets 403. A POST needs `Content-Type:
 * application/json` (else 415) and at most 64 KiB of body (else 413).
 *
 *   GET  /v1/hello   { protocol, bridgeVersion, sessionId, folder, title, cwd, profile, capabilities: [endpoint name] }
 *   GET  /v1/status  { state: "idle" | "working", lastActive,
 *                      pending: { ask: { callId, questions: [{ id, question, options: [label], multi, defaults: [string],
 *                                                              required }] } | null,
 *                                 planReview: { reviewId, title | null } | null,
 *                                 approvals: [{ toolCallId, toolName }] } }
 *                    `defaults`: the labels of the options the form preselects (a text field: its preset value)
 *   GET  /v1/last    { text: string | null }: the text of the last assistant message that has text (text parts
 *                    joined with blank lines; thinking and tool calls left out); null if there is none
 *   GET  /v1/suggestion  { text: string | null, choices: [string] }: omp's composer prediction (the grey suggested
 *                    next prompt) while the composer is empty and the session idle; text is the first choice.
 *                    Null and [] when none is shown or this session can't read it (not the interactive TUI)
 *   GET  /v1/model   { model: { provider, id, name } | null, thinking, levels: [level], models: [{ provider, id, name }] }:
 *                    the session's model, its thinking level ("off" when it has none), the levels that model
 *                    takes ("off" first), and every model it can switch to (the ones with an API key or login)
 *   GET  /v1/events  Server-Sent Events (`event: <name>\ndata: <json>\n\n`): state { state }, turn_end {},
 *                    ask_open { callId, questions }, ask_closed { callId }, plan_review_open { reviewId, title },
 *                    plan_review_closed { reviewId }, approval_open { toolCallId, toolName },
 *                    approval_closed { toolCallId }; a `: keepalive` comment every 15 s
 *   POST /v1/prompt  { text, mode: "auto" | "steer" | "followUp" } → { deliveredAs: "now" | "followUp" | "steer" }
 *   POST /v1/abort   → { ok: true }
 *   POST /v1/model   { provider?, id?, thinking? } → { model, thinking, levels }: switches the model (`provider`
 *                    may be left out when one usable model has that id), then sets the thinking level, which omp
 *                    clamps to what the model takes (the reply says what it became). 400 for a model omp doesn't
 *                    know, an id several providers offer, or a level that isn't off, minimal, low, medium, high,
 *                    xhigh or max; 422 for a model without an API key
 *   POST /v1/ask/answer          { callId, answers: [{ id, selected: [label], custom? }] } → { ok: true };
 *                                409 if that ask isn't open, 400 if a label isn't one of the options. A form ask
 *                                takes answers for some of its questions: the others keep their preselected values,
 *                                and the form's own rules (required, a number, …) run on every field (400 naming the
 *                                question; the ask stays open). An ask without a form needs every question answered
 *   POST /v1/plan-review/answer  { reviewId, choice: "execute" | "compact" | "keep" | "refine" | "save", feedback? }
 *                                → { ok: true }; 409 if omp refuses it; `refine` needs feedback (400)
 *   GET  /v1/session { name | null, context: { tokens, window, percent } | null, cost: USD | null, modes | null,
 *                      fast: bool | null, toolsExpanded: bool | null, jobs: [{ id, label, status }], queued: bool }
 *                    modes: { plan, vibe, goal, loop: "inactive" | "active" | "paused", objective: string | null }
 *                    (null outside the interactive TUI); fast: the priority service tier for the model's family
 *                    (null when the model has none); jobs: running background jobs, then the recent ones
 *   POST /v1/session { name?, toolsExpanded?, fast?, theme? } → the GET body; 400 for a bad value or an unknown
 *                    theme, 422 when a part can't be changed in this session (nothing is changed then)
 *   POST /v1/mode    { mode: "plan" | "vibe" | "goal" | "loop", action, objective?, prompt? } → { modes }:
 *                    plan and vibe take enter | exit; goal enter (needs objective) | pause | resume | drop; loop
 *                    enter (prompt optional) | exit. 409 when omp is busy or another mode blocks it, 400 for a
 *                    request omp refuses, 422 when this session has no mode control (not the TUI, or disabled)
 *   POST /v1/compact { focus? } → { started: true } once omp started compacting; 409 when it can't now (working,
 *                    already compacting, nothing to compact)
 *   POST /v1/btw     { text } → { text }: a side question answered from the session's context without tools or
 *                    history (omp's /btw); 504 after 120 s (the side turn is aborted), 422 when unavailable
 *   GET  /v1/composer  { text, images }: the input box's text and its pending pasted images
 *   POST /v1/composer  { action: "set" | "append" | "clear" | "send", text? } → { text }: set replaces the text,
 *                    append pastes it at the cursor, clear empties it, send does what Enter does (409 when the box
 *                    is empty); 422 without an interactive input box
 *   POST /v1/command { text: "/name args" } → { ok: true }: runs it as if typed into an empty input box and sent,
 *                    and replies once omp's handler is done (so a /rename shows in GET /v1/session at once), or
 *                    after 2 s while it still runs (/compact); 409 "the input box isn't empty" while it holds a draft
 *                    (left untouched), 422 without one
 *   GET  /v1/commands  { commands: [{ name, description, source, aliases: [name] }] }: every slash command this
 *                    session takes (name without "/"; source builtin | extension | prompt | skill | file)
 *   POST /v1/quit    → { ok: true }, then omp shuts down
 *   POST /v1/approval  { toolCallId, decision: "approve" | "deny" } → { ok: true }: answers omp's tool-approval
 *                    dialog for that call ("approve" = approve once). 409 when that approval isn't open, or when
 *                    more than one is (the keyboard must choose then)
 *   GET  /v1/screen  { focus: view | null, overlays: [view], hint? }: what has the keyboard in omp's TUI and what lies
 *                    over it; view = { kind: "editor" | "select" | "form" | "confirm" | "input" | "panel" | "other",
 *                    title?, items?: [{ label, description?, selected? }], index?, text?, component?, lines? }
 *                    (from the component's own description, `describe()`; else its class name and rendered lines).
 *                    422 without an interactive TUI
 *   POST /v1/screen  { action: "up" | "down" | "pageUp" | "pageDown" | "select" | "enter" | "escape" | "tab" |
 *                    "backspace" | "type", index?, label?, text?, resolve?, expect?: { index, label } } → the GET
 *                    body: operates the focused component through omp's own key path (`tui.injectDebugInput`, as
 *                    omp's debug server does). select moves the highlight to the row (index, best label match, else
 *                    the highlighted one) and presses Enter; 400 lists the close labels when none matches. select with
 *                    resolve: true → { index, label, description? }, the row it would choose, nothing done; with
 *                    expect it chooses only that row (409 "the list changed; say it again"). 409 for everything while
 *                    omp waits on a question, plan review or approval; for anything but paging while the input box
 *                    has the keyboard; for type/backspace anywhere while there is a draft (a dialog may pass typing
 *                    on to it); for backspace in a list with an empty filter. A yes/no list at any depth reads as
 *                    kind confirm, its question as title and text. 422 without an interactive TUI
 *   GET  /v1/queue   { items: [{ index, text, kind: "steer" | "followUp", images }] }: the prompts waiting in this session,
 *                    in the order omp delivers them (steers first, then follow-ups), as omp lists them above the input
 *                    box (including the ones it holds back during a compaction); images: images sent with it.
 *                    422 without an interactive TUI
 *   POST /v1/queue   { action: "remove", index, text } | { action: "clear" } → the GET body. remove takes exactly the
 *                    item at index (never an identical one before it), only when its text is still `text` (else 409
 *                    "the queue changed"); 409 too for a steer omp already hands to the model mid-turn, and when this
 *                    omp can only remove by text and an earlier prompt has the same text. clear drops every prompt
 *                    still waiting. The input box is never touched (omp's own Alt+Up puts a queued prompt back into
 *                    it; this doesn't). 422 without an interactive TUI
 *
 * Env: OMP_VOICE_BRIDGE=off disables it; OMP_VOICE_BRIDGE=force also runs it outside interactive
 * main sessions (subagents, print/RPC modes).
 */
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { homedir } from "node:os";
import { basename, dirname, join } from "node:path";

export const BRIDGE_VERSION = "1.0.0";
export const PROTOCOL = 1;
export const MAX_BODY = 64 * 1024;
export const KEEPALIVE_MS = 15_000;

export type Mode = "auto" | "steer" | "followUp";
export type DeliveredAs = "now" | "followUp" | "steer";
export type PlanChoice = "execute" | "compact" | "keep" | "refine" | "save";
const PLAN_CHOICES: readonly string[] = ["execute", "compact", "keep", "refine", "save"] satisfies PlanChoice[];
/** omp's thinking levels, lowest first. */
export const THINKING_LEVELS: readonly string[] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

export interface ModelInfo {
	provider: string;
	id: string;
	name: string;
}
export interface ModelState {
	model: ModelInfo | null;
	thinking: string;
	/** The levels the model takes, lowest first; "off" only when it can't think. */
	levels: string[];
}
/** How a model switch went: "unknown" (omp has no such model), "ambiguous" (several providers offer that id). */
export type SetModelResult = "ok" | "unknown" | "ambiguous" | "no-key";

export interface SessionInfo {
	sessionId: string;
	folder: string;
	title: string | null;
	cwd: string;
	profile: string;
}

// Same shapes as crates/engine/src/dialog.rs (serde camelCase).
export interface PendingQuestion {
	id: string;
	question: string;
	options: string[];
	multi: boolean;
	/** The labels of the options the form preselects; a text field's preset value. */
	defaults: string[];
	/** The form refuses to be sent while this field is empty. */
	required: boolean;
}
export interface PendingAsk {
	callId: string;
	questions: PendingQuestion[];
}
export interface PendingPlan {
	reviewId: string;
	title: string | null;
}
export interface PendingApproval {
	toolCallId: string;
	toolName: string;
}
export interface Pending {
	ask: PendingAsk | null;
	planReview: PendingPlan | null;
	approvals: PendingApproval[];
}
export interface AskAnswer {
	id: string;
	selected: string[];
	custom?: string;
}

/** A built-in mode's state: plan and goal can be paused, loop too; vibe is on or off. */
export type ModeStatus = "inactive" | "active" | "paused";
/** omp's modes (`ctx.sessionModes.getState()`), flattened. */
export interface Modes {
	plan: ModeStatus;
	vibe: ModeStatus;
	goal: ModeStatus;
	loop: ModeStatus;
	/** The goal's objective while a goal is active or paused. */
	objective: string | null;
}
export interface ContextUsage {
	tokens: number;
	window: number;
	percent: number;
}
export interface JobInfo {
	id: string;
	label: string;
	status: string;
}
/** `GET /v1/session`. */
export interface SessionState {
	name: string | null;
	context: ContextUsage | null;
	cost: number | null;
	modes: Modes | null;
	fast: boolean | null;
	toolsExpanded: boolean | null;
	jobs: JobInfo[];
	queued: boolean;
}
/** `POST /v1/session`: the parts to change. */
export interface SessionChange {
	name?: string;
	toolsExpanded?: boolean;
	fast?: boolean;
	theme?: string;
}
export type ModeName = "plan" | "vibe" | "goal" | "loop";
export type ModeAction = "enter" | "exit" | "pause" | "resume" | "drop";
/** One `ctx.sessionModes.set` request, with only the fields omp takes. */
export type ModeRequest = { mode: ModeName; action: ModeAction; objective?: string; prompt?: string };
/** `ctx.sessionModes.set`'s answer, as far as the bridge reads it. */
export type ModeResult = { ok: boolean; code?: string; message?: string; state?: unknown };
export type ComposerAction = "set" | "append" | "clear" | "send";
export interface ComposerState {
	text: string;
	images: number;
}
export interface CommandInfo {
	name: string;
	description: string;
	source: string;
	aliases: string[];
}
export type ApprovalDecision = "approve" | "deny";
export type QueueKind = "steer" | "followUp";
/** One prompt waiting in the session (`GET /v1/queue`). */
export interface QueueItem {
	index: number;
	text: string;
	kind: QueueKind;
	/** Images sent with it. */
	images: number;
}
export interface QueueState {
	items: QueueItem[];
}

/** One SSE client. */
export interface EventSink {
	event(name: string, data: unknown): void;
	close(): void;
}

export interface HandlerDeps {
	token: string;
	port: number;
	/** Called without options when idle (starts a turn), with `deliverAs` when busy. */
	sendUserMessage(text: string, opts?: { deliverAs: "followUp" | "steer" }): unknown;
	abort(): void;
	isIdle(): boolean;
	lastActive(): number;
	info(): SessionInfo;
	/** The session's current branch, oldest entry first (`ctx.sessionManager.getBranch()`). */
	branch(): readonly unknown[];
	/** The composer prediction choices while the composer is empty; [] when none is shown. */
	suggestion(): string[];
	pending(): Pending;
	/** Hands well-formed voice answers to the open ask: false if it closed or was answered meanwhile; a string says why its form refuses them. */
	answerAsk(callId: string, answers: AskAnswer[]): boolean | string;
	/** `ctx.resolvePlanReview`; false when omp refuses (unknown review, already answered). */
	answerPlanReview(reviewId: string, choice: PlanChoice, feedback: string | undefined): boolean | Promise<boolean>;
	/** The session's model and thinking level now. */
	modelState(): ModelState;
	/** The models the session can switch to: the ones with an API key or login. */
	models(): ModelInfo[];
	/** Switches the model; `provider` undefined: the usable model with that id. */
	setModel(provider: string | undefined, id: string): SetModelResult | Promise<SetModelResult>;
	/** Sets the thinking level (one of THINKING_LEVELS); omp clamps it to what the model takes. */
	setThinking(level: string): void;
	/** Adds an SSE client; returns the function that removes it. */
	subscribe(sink: EventSink): () => void;
	/** Default KEEPALIVE_MS. */
	keepaliveMs?: number;
	/** `GET /v1/session`. */
	session(): SessionState;
	/** Changes the given parts; throws an HttpError (422) before changing anything when a part isn't available. */
	setSession(change: SessionChange): Promise<void>;
	/** `ctx.sessionModes.set`; undefined when the session has no mode control. */
	setMode(request: ModeRequest): Promise<ModeResult | undefined>;
	/** Resolves once omp started compacting; throws an HttpError (409, 422) when it can't. */
	compact(focus: string | undefined): Promise<void>;
	/** A side turn's answer (`ctx.runEphemeralTurn`, no tools); throws an HttpError (422) when unavailable. */
	btw(text: string, signal: AbortSignal): Promise<string>;
	/** Default BTW_TIMEOUT_MS. */
	btwTimeoutMs?: number;
	/** The input box; throws an HttpError (422) without one. */
	composer(): ComposerState;
	/** Changes or sends the input box; the text after. Throws an HttpError (409 empty on send, 422 without one). */
	editComposer(action: ComposerAction, text: string | undefined): string;
	/**
	 * Runs a slash command through omp's Enter handler; resolves once omp's handler is done (never rejects: omp shows
	 * its own errors). Throws an HttpError (409 draft present, 422 without a box).
	 */
	runCommand(text: string): Promise<void>;
	/** Default COMMAND_SETTLE_MS. */
	commandSettleMs?: number;
	/** Every slash command the session takes. */
	commands(): Promise<CommandInfo[]>;
	/** `ctx.shutdown()`; called after the reply is written. */
	quit(): void;
	/** Answers the open approval dialog of that call; a string says why it can't be answered (409). */
	answerApproval(toolCallId: string, decision: ApprovalDecision): true | string;
	/** `GET /v1/screen`; throws an HttpError (422) without an interactive TUI. */
	screen(): ScreenState;
	/** Operates the focused component; the screen after (`select` with `resolve`: the row it would choose). Throws an HttpError (400, 409, 422). */
	operateScreen(request: ScreenRequest): Promise<ScreenState | ScreenRow>;
	/** `GET /v1/queue`; throws an HttpError (422) when this session's queue can't be reached. */
	queue(): QueueState;
	/** Removes the waiting prompt at `index` if its text is still `text`; a string says why not (409). Throws an HttpError (422). */
	removeQueued(index: number, text: string): true | string;
	/** Drops every prompt still waiting. Throws an HttpError (422). */
	clearQueue(): void;
}

/** How long `POST /v1/btw` waits for the side answer. */
export const BTW_TIMEOUT_MS = 120_000;
/** How long `POST /v1/compact` waits for omp to start or refuse before it reports the compaction started. */
export const COMPACT_START_MS = 2_500;
/** How long `POST /v1/command` waits for omp's handler before it replies while the command still runs. */
export const COMMAND_SETTLE_MS = 2_000;
/** The endpoints this bridge serves (`GET /v1/hello` capabilities). */
export const CAPABILITIES: readonly string[] = [
	"status",
	"last",
	"suggestion",
	"model",
	"events",
	"prompt",
	"abort",
	"ask",
	"planReview",
	"session",
	"mode",
	"compact",
	"btw",
	"composer",
	"command",
	"commands",
	"quit",
	"approval",
	"screen",
	"queue",
];

type Handler = (req: IncomingMessage, res: ServerResponse) => void;
const STREAM = Symbol("stream");
type Result = [status: number, body: unknown, after?: () => void] | typeof STREAM;

/** A refusal with its HTTP status; deps throw it to answer 4xx. */
export class HttpError extends Error {
	constructor(
		readonly status: number,
		message: string,
	) {
		super(message);
	}
}

/** The protocol v1 request handler. Never throws: every failure becomes a JSON error reply. */
export function createHandler(deps: HandlerDeps): Handler {
	const expected = digest(`Bearer ${deps.token}`);
	const host = `127.0.0.1:${deps.port}`;

	async function route(req: IncomingMessage): Promise<Result> {
		if (req.headers.origin !== undefined) throw new HttpError(403, "requests with an Origin header are refused");
		if (req.headers.host !== host) throw new HttpError(403, `Host must be ${host}`);
		if (!timingSafeEqual(digest(req.headers.authorization ?? ""), expected)) throw new HttpError(401, "missing or wrong token");

		const path = (req.url ?? "/").split("?")[0];
		const method = req.method ?? "GET";
		switch (path) {
			case "/v1/hello":
				if (method !== "GET") throw new HttpError(405, "use GET");
				return [200, { protocol: PROTOCOL, bridgeVersion: BRIDGE_VERSION, ...deps.info(), capabilities: [...CAPABILITIES] }];
			case "/v1/status":
				if (method !== "GET") throw new HttpError(405, "use GET");
				return [200, { state: deps.isIdle() ? "idle" : "working", lastActive: deps.lastActive(), pending: deps.pending() }];
			case "/v1/last":
				if (method !== "GET") throw new HttpError(405, "use GET");
				return [200, { text: lastAssistantText(deps.branch()) }];
			case "/v1/suggestion": {
				if (method !== "GET") throw new HttpError(405, "use GET");
				const choices = deps.isIdle() ? deps.suggestion() : [];
				return [200, { text: choices[0] ?? null, choices }];
			}
			case "/v1/events":
				if (method !== "GET") throw new HttpError(405, "use GET");
				return STREAM;
			case "/v1/prompt":
				return prompt(await jsonBody(req));
			case "/v1/abort":
				await jsonBody(req);
				deps.abort();
				return [200, { ok: true }];
			case "/v1/model":
				if (method === "GET") return [200, { ...deps.modelState(), models: deps.models() }];
				if (method === "POST") return setModel(await jsonBody(req));
				throw new HttpError(405, "use GET or POST");
			case "/v1/ask/answer":
				return askAnswer(await jsonBody(req));
			case "/v1/plan-review/answer":
				return planAnswer(await jsonBody(req));
			case "/v1/session":
				if (method === "GET") return [200, deps.session()];
				if (method === "POST") return setSession(await jsonBody(req));
				throw new HttpError(405, "use GET or POST");
			case "/v1/mode":
				return setMode(await jsonBody(req));
			case "/v1/compact":
				return compact(await jsonBody(req));
			case "/v1/btw":
				return btw(await jsonBody(req));
			case "/v1/composer":
				if (method === "GET") return [200, deps.composer()];
				if (method === "POST") return editComposer(await jsonBody(req));
				throw new HttpError(405, "use GET or POST");
			case "/v1/command":
				return command(await jsonBody(req));
			case "/v1/commands":
				if (method !== "GET") throw new HttpError(405, "use GET");
				return [200, { commands: await deps.commands() }];
			case "/v1/quit":
				await jsonBody(req);
				return [200, { ok: true }, () => deps.quit()];
			case "/v1/approval":
				return approval(await jsonBody(req));
			case "/v1/screen":
				if (method === "GET") return [200, deps.screen()];
				if (method === "POST") return screen(await jsonBody(req));
				throw new HttpError(405, "use GET or POST");
			case "/v1/queue":
				if (method === "GET") return [200, deps.queue()];
				if (method === "POST") return editQueue(await jsonBody(req));
				throw new HttpError(405, "use GET or POST");
			default:
				throw new HttpError(404, "not found");
		}
	}

	function prompt(body: unknown): Result {
		const b = object(body);
		const text = b.text;
		const mode = "mode" in b ? b.mode : "auto";
		if (typeof text !== "string" || !text.trim()) throw new HttpError(400, "text must be a non-empty string");
		if (mode !== "auto" && mode !== "steer" && mode !== "followUp") throw new HttpError(400, 'mode must be "auto", "steer" or "followUp"');
		if (deps.isIdle()) {
			settle(deps.sendUserMessage(text));
			return [200, { deliveredAs: "now" satisfies DeliveredAs }];
		}
		const deliverAs = mode === "steer" ? "steer" : "followUp";
		settle(deps.sendUserMessage(text, { deliverAs }));
		return [200, { deliveredAs: deliverAs satisfies DeliveredAs }];
	}

	function askAnswer(body: unknown): Result {
		const b = object(body);
		const callId = b.callId;
		if (typeof callId !== "string" || !callId) throw new HttpError(400, "callId must be a non-empty string");
		if (!Array.isArray(b.answers)) throw new HttpError(400, "answers must be an array");
		const open = deps.pending().ask;
		if (!open || open.callId !== callId) throw new HttpError(409, "that ask is not open");

		const answers: AskAnswer[] = [];
		for (const raw of b.answers) {
			const a = object(raw, "each answer");
			const question = open.questions.find(q => q.id === a.id);
			if (!question) throw new HttpError(400, `no question with id ${JSON.stringify(a.id)}`);
			if (answers.some(x => x.id === question.id)) throw new HttpError(400, `question ${question.id} is answered twice`);
			if (!Array.isArray(a.selected) || a.selected.some(s => typeof s !== "string")) {
				throw new HttpError(400, "selected must be an array of option labels");
			}
			const selected = a.selected as string[];
			for (const label of selected) {
				if (!question.options.includes(label)) throw new HttpError(400, `${JSON.stringify(label)} is not an option of ${question.id}`);
			}
			if (new Set(selected).size !== selected.length) throw new HttpError(400, `an option of ${question.id} is selected twice`);
			if (a.custom !== undefined && typeof a.custom !== "string") throw new HttpError(400, "custom must be a string");
			const custom = typeof a.custom === "string" && a.custom.trim() ? a.custom.trim() : undefined;
			if (!question.multi && selected.length > 1) throw new HttpError(400, `${question.id} takes one option`);
			if (!question.multi && selected.length === 0 && custom === undefined) throw new HttpError(400, `${question.id} needs an option or custom text`);
			answers.push(custom === undefined ? { id: question.id, selected } : { id: question.id, selected, custom });
		}
		const outcome = deps.answerAsk(callId, answers);
		if (outcome === false) throw new HttpError(409, "that ask is not open");
		if (typeof outcome === "string") throw new HttpError(400, outcome);
		return [200, { ok: true }];
	}

	async function planAnswer(body: unknown): Promise<Result> {
		const b = object(body);
		const { reviewId, choice, feedback } = b;
		if (typeof reviewId !== "string" || !reviewId) throw new HttpError(400, "reviewId must be a non-empty string");
		if (typeof choice !== "string" || !PLAN_CHOICES.includes(choice)) {
			throw new HttpError(400, 'choice must be "execute", "compact", "keep", "refine" or "save"');
		}
		if (feedback !== undefined && feedback !== null && typeof feedback !== "string") throw new HttpError(400, "feedback must be a string");
		const text = typeof feedback === "string" && feedback.trim() ? feedback.trim() : undefined;
		if (choice === "refine" && text === undefined) throw new HttpError(400, "refine needs feedback");
		const ok = await deps.answerPlanReview(reviewId, choice as PlanChoice, text);
		if (ok !== true) throw new HttpError(409, "that plan review is not open");
		return [200, { ok: true }];
	}

	async function setModel(body: unknown): Promise<Result> {
		const { provider, id, thinking } = object(body);
		if (provider !== undefined && (typeof provider !== "string" || !provider)) throw new HttpError(400, "provider must be a non-empty string");
		if (id !== undefined && (typeof id !== "string" || !id)) throw new HttpError(400, "id must be a non-empty string");
		if (provider !== undefined && id === undefined) throw new HttpError(400, "provider needs an id");
		if (thinking !== undefined && (typeof thinking !== "string" || !THINKING_LEVELS.includes(thinking))) {
			throw new HttpError(400, `thinking must be one of ${THINKING_LEVELS.join(", ")}`);
		}
		if (id === undefined && thinking === undefined) throw new HttpError(400, "give a model id, a thinking level or both");
		if (typeof id === "string") {
			const p = provider as string | undefined;
			const name = p === undefined ? id : `${p}/${id}`;
			const result = await deps.setModel(p, id);
			if (result === "unknown") throw new HttpError(400, `omp has no model ${name}`);
			if (result === "ambiguous") throw new HttpError(400, `several providers offer ${id}; give a provider`);
			if (result === "no-key") throw new HttpError(422, `no API key for ${name}`);
		}
		if (typeof thinking === "string") deps.setThinking(thinking);
		return [200, deps.modelState()];
	}

	async function setSession(body: unknown): Promise<Result> {
		const { name, toolsExpanded, fast, theme } = object(body);
		if (name !== undefined && (typeof name !== "string" || !name.trim())) throw new HttpError(400, "name must be a non-empty string");
		if (toolsExpanded !== undefined && typeof toolsExpanded !== "boolean") throw new HttpError(400, "toolsExpanded must be true or false");
		if (fast !== undefined && typeof fast !== "boolean") throw new HttpError(400, "fast must be true or false");
		if (theme !== undefined && (typeof theme !== "string" || !theme.trim())) throw new HttpError(400, "theme must be a non-empty string");
		if (name === undefined && toolsExpanded === undefined && fast === undefined && theme === undefined) {
			throw new HttpError(400, "give a name, toolsExpanded, fast or theme");
		}
		const change: SessionChange = {};
		if (typeof name === "string") change.name = name.trim();
		if (typeof toolsExpanded === "boolean") change.toolsExpanded = toolsExpanded;
		if (typeof fast === "boolean") change.fast = fast;
		if (typeof theme === "string") change.theme = theme.trim();
		await deps.setSession(change);
		return [200, deps.session()];
	}

	async function setMode(body: unknown): Promise<Result> {
		const { mode, action, objective, prompt } = object(body);
		const actions = typeof mode === "string" ? MODE_ACTIONS[mode] : undefined;
		if (!actions) throw new HttpError(400, 'mode must be "plan", "vibe", "goal" or "loop"');
		if (typeof action !== "string" || !actions.includes(action)) throw new HttpError(400, `${mode} takes ${actions.join(", ")}`);
		if (objective !== undefined && (typeof objective !== "string" || !objective.trim())) throw new HttpError(400, "objective must be a non-empty string");
		if (prompt !== undefined && (typeof prompt !== "string" || !prompt.trim())) throw new HttpError(400, "prompt must be a non-empty string");
		const request: ModeRequest = { mode: mode as ModeName, action: action as ModeAction };
		if (mode === "goal" && action === "enter") {
			if (typeof objective !== "string") throw new HttpError(400, "a goal needs an objective");
			request.objective = objective.trim();
		} else if (objective !== undefined) {
			throw new HttpError(400, "only goal enter takes an objective");
		}
		if (mode === "loop" && action === "enter") {
			if (typeof prompt === "string") request.prompt = prompt.trim();
		} else if (prompt !== undefined) {
			throw new HttpError(400, "only loop enter takes a prompt");
		}
		const result = await deps.setMode(request);
		if (!result) throw new HttpError(422, "this session has no mode control (not the interactive TUI)");
		if (!result.ok) {
			const why = result.message || `omp refused (${result.code ?? "unknown"})`;
			if (result.code === "busy" || result.code === "conflict") throw new HttpError(409, why);
			if (result.code === "disabled") throw new HttpError(422, why);
			throw new HttpError(400, why);
		}
		return [200, { modes: modesOf(result.state) }];
	}

	async function compact(body: unknown): Promise<Result> {
		const { focus } = object(body);
		if (focus !== undefined && focus !== null && typeof focus !== "string") throw new HttpError(400, "focus must be a string");
		await deps.compact(typeof focus === "string" && focus.trim() ? focus.trim() : undefined);
		return [200, { started: true }];
	}

	async function btw(body: unknown): Promise<Result> {
		const { text } = object(body);
		if (typeof text !== "string" || !text.trim()) throw new HttpError(400, "text must be a non-empty string");
		const ac = new AbortController();
		const ms = deps.btwTimeoutMs ?? BTW_TIMEOUT_MS;
		const { promise: timedOut, resolve } = Promise.withResolvers<"timeout">();
		const timer = setTimeout(() => resolve("timeout"), ms);
		try {
			const answer = deps.btw(text.trim(), ac.signal);
			const first = await Promise.race([answer, timedOut]);
			if (first === "timeout") {
				ac.abort(new Error("the side question timed out"));
				settle(answer);
				throw new HttpError(504, `no answer within ${Math.round(ms / 1000)} s`);
			}
			return [200, { text: first }];
		} finally {
			clearTimeout(timer);
		}
	}

	function editComposer(body: unknown): Result {
		const { action, text } = object(body);
		if (action !== "set" && action !== "append" && action !== "clear" && action !== "send") {
			throw new HttpError(400, 'action must be "set", "append", "clear" or "send"');
		}
		if (action === "set" && typeof text !== "string") throw new HttpError(400, "set needs text");
		if (action === "append" && (typeof text !== "string" || !text)) throw new HttpError(400, "append needs non-empty text");
		if ((action === "clear" || action === "send") && text !== undefined) throw new HttpError(400, `${action} takes no text`);
		return [200, { text: deps.editComposer(action, typeof text === "string" ? text : undefined) }];
	}

	async function command(body: unknown): Promise<Result> {
		const { text } = object(body);
		if (typeof text !== "string" || !/^\/\S/.test(text.trim())) throw new HttpError(400, 'text must be a slash command ("/name ...")');
		if (/[\r\n]/.test(text.trim())) throw new HttpError(400, "a slash command is one line");
		const done = deps.runCommand(text.trim());
		const { promise: waited, resolve } = Promise.withResolvers<void>();
		const timer = setTimeout(resolve, deps.commandSettleMs ?? COMMAND_SETTLE_MS);
		try {
			await Promise.race([done, waited]);
		} finally {
			clearTimeout(timer);
		}
		return [200, { ok: true }];
	}

	function approval(body: unknown): Result {
		const { toolCallId, decision } = object(body);
		if (typeof toolCallId !== "string" || !toolCallId) throw new HttpError(400, "toolCallId must be a non-empty string");
		if (decision !== "approve" && decision !== "deny") throw new HttpError(400, 'decision must be "approve" or "deny"');
		const outcome = deps.answerApproval(toolCallId, decision);
		if (outcome !== true) throw new HttpError(409, outcome);
		return [200, { ok: true }];
	}

	async function screen(body: unknown): Promise<Result> {
		const { action, index, label, text, resolve, expect } = object(body);
		if (typeof action !== "string" || !(SCREEN_ACTIONS as readonly string[]).includes(action)) {
			throw new HttpError(400, `action must be one of ${SCREEN_ACTIONS.join(", ")}`);
		}
		const request: ScreenRequest = { action: action as ScreenAction };
		if (index !== undefined || label !== undefined) {
			if (action !== "select") throw new HttpError(400, "only select takes an index or a label");
			if (index !== undefined && label !== undefined) throw new HttpError(400, "give an index or a label, not both");
			if (index !== undefined && (typeof index !== "number" || !Number.isInteger(index) || index < 0)) throw new HttpError(400, "index must be a whole number from 0");
			if (label !== undefined && (typeof label !== "string" || !label.trim())) throw new HttpError(400, "label must be a non-empty string");
			if (typeof index === "number") request.index = index;
			if (typeof label === "string") request.label = label.trim();
		}
		if (resolve !== undefined || expect !== undefined) {
			if (action !== "select") throw new HttpError(400, "only select takes resolve or expect");
			if (resolve !== undefined && typeof resolve !== "boolean") throw new HttpError(400, "resolve must be true or false");
			if (resolve === true) request.resolve = true;
			if (expect !== undefined) {
				const e = object(expect, "expect");
				if (typeof e.index !== "number" || !Number.isInteger(e.index) || e.index < 0 || typeof e.label !== "string") {
					throw new HttpError(400, "expect must be { index, label }");
				}
				request.expect = { index: e.index, label: e.label };
			}
		}
		if (action === "type") {
			if (typeof text !== "string" || !text) throw new HttpError(400, "type needs text");
			if (/[\u0000-\u001f\u007f]/.test(text)) throw new HttpError(400, "text can't hold control characters (use the key actions)");
			request.text = text;
		} else if (text !== undefined) {
			throw new HttpError(400, "only type takes text");
		}
		return [200, await deps.operateScreen(request)];
	}

	function editQueue(body: unknown): Result {
		const { action, index, text } = object(body);
		if (action === "clear") {
			if (index !== undefined || text !== undefined) throw new HttpError(400, "clear takes no index or text");
			deps.clearQueue();
		} else if (action === "remove") {
			if (typeof index !== "number" || !Number.isInteger(index) || index < 0) throw new HttpError(400, "index must be a whole number from 0");
			if (typeof text !== "string") throw new HttpError(400, "remove needs the item's text");
			const outcome = deps.removeQueued(index, text);
			if (outcome !== true) throw new HttpError(409, outcome);
		} else {
			throw new HttpError(400, 'action must be "remove" or "clear"');
		}
		return [200, deps.queue()];
	}

	/** SSE: the reply stays open; events and keepalives are written until either side closes. */
	function stream(req: IncomingMessage, res: ServerResponse): void {
		if (res.destroyed || req.socket?.destroyed) return; // the client left before we got here
		let closed = false;
		let unsubscribe = (): void => {};
		let timer: ReturnType<typeof setInterval> | undefined;
		const close = (): void => {
			if (closed) return;
			closed = true;
			clearInterval(timer);
			unsubscribe();
			try {
				res.end();
			} catch {}
		};
		const write = (chunk: string): void => {
			if (closed) return;
			try {
				res.write(chunk);
			} catch {
				close();
			}
		};
		res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store", connection: "keep-alive" });
		// Disconnects: Node reports them on `res` and the socket; Bun only on the socket (and only while the
		// request isn't resumed, so a GET stream never calls `req.resume()`), and as an `error` on `req`.
		try {
			// An open event stream must never keep omp alive or be cut as idle.
			req.socket?.setTimeout?.(0);
			req.socket?.unref?.();
			req.socket?.once?.("close", close);
		} catch {}
		req.on("error", close);
		res.on("close", close);
		res.on("error", close);
		write(": connected\n\n");
		if (closed) return;
		unsubscribe = deps.subscribe({ event: (name, data) => write(`event: ${name}\ndata: ${JSON.stringify(data)}\n\n`), close });
		timer = setInterval(() => write(": keepalive\n\n"), deps.keepaliveMs ?? KEEPALIVE_MS);
		timer.unref?.();
	}

	return (req, res) => {
		const done = (status: number, body: unknown, after?: () => void) => {
			// Discard any body we didn't read so the connection can finish cleanly.
			req.resume();
			if (after) afterReply(res, after);
			reply(res, status, body);
		};
		const fail = (err: unknown) => done(err instanceof HttpError ? err.status : 500, { error: messageOf(err) });
		try {
			route(req).then(result => {
				if (result !== STREAM) return done(...result);
				try {
					stream(req, res);
				} catch (err) {
					fail(err);
				}
			}, fail);
		} catch (err) {
			fail(err);
		}
	};
}

/** A JSON object, else 400. */
function object(value: unknown, what = "body"): Record<string, unknown> {
	if (typeof value !== "object" || value === null || Array.isArray(value)) throw new HttpError(400, `${what} must be a JSON object`);
	return value as Record<string, unknown>;
}

/** Runs `fn` once the reply has gone out (or the client left), at most once; a throw is swallowed. */
function afterReply(res: ServerResponse, fn: () => void): void {
	let ran = false;
	const run = (): void => {
		if (ran) return;
		ran = true;
		clearTimeout(fallback);
		try {
			fn();
		} catch {}
	};
	res.once("finish", run);
	res.once("close", run);
	// Never wait on a reply that neither finishes nor closes.
	const fallback = setTimeout(run, 1_000);
	fallback.unref?.();
}

/** The actions each mode takes. */
const MODE_ACTIONS: Record<string, readonly ModeAction[]> = {
	plan: ["enter", "exit"],
	vibe: ["enter", "exit"],
	goal: ["enter", "pause", "resume", "drop"],
	loop: ["enter", "exit"],
};

/** omp's `sessionModes.getState()` (`{ plan: { status }, …, goal: { status, objective } }`) as flat `Modes`. */
export function modesOf(state: unknown): Modes {
	const s = (state ?? {}) as Record<string, { status?: unknown; objective?: unknown } | undefined>;
	const status = (m: string): ModeStatus => {
		const v = s[m]?.status;
		return v === "active" || v === "paused" ? v : "inactive";
	};
	const goal = status("goal");
	const objective = s.goal?.objective;
	return {
		plan: status("plan"),
		vibe: status("vibe"),
		goal,
		loop: status("loop"),
		objective: goal !== "inactive" && typeof objective === "string" && objective ? objective : null,
	};
}

/**
 * The text of the newest assistant message in `branch` that has any: its text blocks joined with blank
 * lines (thinking and tool-call blocks left out). Null if no assistant message has text.
 */
export function lastAssistantText(branch: readonly unknown[]): string | null {
	for (let i = branch.length - 1; i >= 0; i--) {
		const entry = branch[i] as { type?: unknown; message?: { role?: unknown; content?: unknown } } | null;
		if (entry?.type !== "message" || entry.message?.role !== "assistant") continue;
		const content = entry.message.content;
		const parts = typeof content === "string" ? [content] : Array.isArray(content) ? content.map(textOf) : [];
		const text = parts.map(p => p.trim()).filter(Boolean).join("\n\n");
		if (text) return text;
	}
	return null;
}

function textOf(block: unknown): string {
	const b = block as { type?: unknown; text?: unknown } | null;
	return b?.type === "text" && typeof b.text === "string" ? b.text : "";
}

/** POST bodies: JSON content type (415), at most MAX_BODY bytes (413), valid JSON (400). Empty → `{}`. */
async function jsonBody(req: IncomingMessage): Promise<unknown> {
	if (req.method !== "POST") throw new HttpError(405, "use POST");
	const type = String(req.headers["content-type"] ?? "").split(";")[0].trim().toLowerCase();
	if (type !== "application/json") throw new HttpError(415, "Content-Type must be application/json");
	const raw = await readBody(req);
	if (!raw.trim()) return {};
	try {
		return JSON.parse(raw);
	} catch {
		throw new HttpError(400, "body is not valid JSON");
	}
}

function readBody(req: IncomingMessage): Promise<string> {
	const { promise, resolve, reject } = Promise.withResolvers<string>();
	const chunks: Buffer[] = [];
	let size = 0;
	req.on("data", (chunk: Buffer) => {
		size += chunk.length;
		if (size <= MAX_BODY) chunks.push(chunk);
	});
	req.on("end", () => {
		if (size > MAX_BODY) reject(new HttpError(413, "body over 64 KiB"));
		else resolve(Buffer.concat(chunks).toString("utf8"));
	});
	req.on("error", reject);
	return promise;
}

function reply(res: ServerResponse, status: number, body: unknown): void {
	try {
		if (res.headersSent) {
			res.end();
			return;
		}
		const json = JSON.stringify(body);
		res.writeHead(status, {
			"content-type": "application/json; charset=utf-8",
			"content-length": Buffer.byteLength(json),
			"cache-control": "no-store",
		});
		res.end(json);
	} catch {
		try {
			res.destroy();
		} catch {}
	}
}

/** SHA-256 first, so `timingSafeEqual` always compares equal lengths. */
function digest(s: string): Buffer {
	return createHash("sha256").update(s, "utf8").digest();
}

/** `sendUserMessage` may return a promise; a rejection must never become an unhandled one. */
function settle(result: unknown): void {
	if (result instanceof Promise) result.then(undefined, () => {});
}

function messageOf(err: unknown): string {
	return err instanceof Error ? err.message : String(err);
}

// ---- open dialogs and SSE clients -------------------------------------------------------------

/** What is open in this session, and the SSE clients told about every change. */
export class Hub {
	#sinks = new Set<EventSink>();
	#ask: { info: PendingAsk; answered: boolean; check: AskCheck; resolve(answers: AskAnswer[]): void } | undefined;
	#plan: PendingPlan | null = null;
	#approvals: PendingApproval[] = [];

	subscribe(sink: EventSink): () => void {
		this.#sinks.add(sink);
		return () => {
			this.#sinks.delete(sink);
		};
	}

	emit(name: string, data: unknown): void {
		for (const sink of [...this.#sinks]) {
			try {
				sink.event(name, data);
			} catch {
				this.#sinks.delete(sink);
			}
		}
	}

	/** Ends every SSE stream (the server is stopping). */
	closeAll(): void {
		const sinks = [...this.#sinks];
		this.#sinks.clear();
		for (const sink of sinks) {
			try {
				sink.close();
			} catch {}
		}
	}

	pending(): Pending {
		const ask = this.#ask?.info;
		return {
			ask: ask ? { callId: ask.callId, questions: ask.questions.map(q => ({ ...q, options: [...q.options], defaults: [...q.defaults] })) } : null,
			planReview: this.#plan ? { ...this.#plan } : null,
			approvals: this.#approvals.map(a => ({ ...a })),
		};
	}

	/**
	 * Opens an ask for voice answers; the promise resolves with the first answer `check` accepts. A form's `check`
	 * takes answers to some of its questions; without one every question needs an answer.
	 */
	openAsk(callId: string, questions: PendingQuestion[], check: AskCheck = everyQuestion(questions)): Promise<AskAnswer[]> {
		if (this.#ask) this.closeAsk(this.#ask.info.callId);
		const { promise, resolve } = Promise.withResolvers<AskAnswer[]>();
		this.#ask = { info: { callId, questions }, answered: false, check, resolve };
		this.emit("ask_open", { callId, questions });
		return promise;
	}

	/** False if that ask closed or was answered meanwhile; a string says why its form refuses the answers (it stays open). */
	answerAsk(callId: string, answers: AskAnswer[]): boolean | string {
		const ask = this.#ask;
		if (!ask || ask.info.callId !== callId || ask.answered) return false;
		const refused = ask.check(answers);
		if (refused !== undefined) return refused;
		ask.answered = true;
		ask.resolve(answers);
		return true;
	}

	closeAsk(callId: string): void {
		if (this.#ask?.info.callId !== callId) return;
		this.#ask = undefined;
		this.emit("ask_closed", { callId });
	}

	openPlan(reviewId: string, title: string | null): void {
		if (!reviewId) return;
		if (this.#plan && this.#plan.reviewId !== reviewId) this.closePlan(this.#plan.reviewId);
		this.#plan = { reviewId, title };
		this.emit("plan_review_open", { reviewId, title });
	}

	closePlan(reviewId: string): void {
		if (this.#plan?.reviewId !== reviewId) return;
		this.#plan = null;
		this.emit("plan_review_closed", { reviewId });
	}

	openApproval(toolCallId: string, toolName: string): void {
		if (!toolCallId || this.#approvals.some(a => a.toolCallId === toolCallId)) return;
		this.#approvals.push({ toolCallId, toolName });
		this.emit("approval_open", { toolCallId, toolName });
	}

	closeApproval(toolCallId: string): void {
		const i = this.#approvals.findIndex(a => a.toolCallId === toolCallId);
		if (i < 0) return;
		this.#approvals.splice(i, 1);
		this.emit("approval_closed", { toolCallId });
	}

	/** A run ended or the session changed: nothing can still be waiting for approval. */
	clearApprovals(): void {
		for (const a of [...this.#approvals]) this.closeApproval(a.toolCallId);
	}
}

/** An ask without a form: every question needs an answer. */
function everyQuestion(questions: readonly PendingQuestion[]): AskCheck {
	return answers => {
		const missing = questions.find(q => !answers.some(a => a.id === q.id));
		return missing ? `every question needs an answer (${missing.id} has none)` : undefined;
	};
}

// ---- the ask wrapper -------------------------------------------------------------

type TextBlock = { type: string; text?: string };
export type ToolResult = { content: TextBlock[]; details?: unknown; isError?: boolean };
/** The built-in ask's parameters since omp 18.18.3: one HTML `<form>`. */
export type AskParams = { html: string };
export type InvokeTool = (params: AskParams, opts: { signal?: AbortSignal }) => Promise<unknown>;

/** Why an ask's form refuses well-formed voice answers (its own rules: required, a number, no "Other"), else undefined. */
export type AskCheck = (answers: AskAnswer[]) => string | undefined;

/** A run of text in omp's parsed form. */
export type FormSpan = { text: string };
/** One option of a radio group, checkbox group or `<select>`. */
export type FormOption = { value: string; label: FormSpan[]; checked: boolean; disabled: boolean };
/** One control of omp's parsed form (`@oh-my-pi/pi-tui/html-form/parse`), as far as the bridge reads it. */
export type FormField =
	| { kind: "choice"; name: string; multi: boolean; other: boolean; options: FormOption[]; required?: boolean }
	| { kind: "text"; name: string; type?: string; value?: string; required?: boolean };
export type ParsedForm = { fields: FormField[] };
/**
 * omp's own form rules (`@oh-my-pi/pi-tui/html-form/parse` and `/data`), the ones its built-in ask uses, so a
 * voice answer becomes exactly the form data a keyboard answer would.
 */
export type FormKit = {
	parseHtmlForm(html: string): ParsedForm;
	spansText(spans: FormSpan[]): string;
	/** What each field asks: its label, else the text before it, else its section title. */
	fieldQuestions(form: ParsedForm): Map<FormField, string>;
	/** The data of the form as shown: hidden inputs and the preselected values. */
	defaultFormData(form: ParsedForm): Record<string, unknown>;
	/** A choice field's value from the checked option indexes and its "Other" text. */
	choiceValue(field: FormField, checked: Set<number>, other?: string): unknown;
	/** A text field's value (a number for number inputs). */
	textValue(field: FormField, text: string): unknown;
	/** Why the form refuses `value` ("Required", "Enter a number", …), else undefined. */
	fieldError(field: FormField, value: unknown): string | undefined;
	/** The built-in ask's `details.answers`: `{ name, question, answer }` per field. */
	formAnswers(form: ParsedForm, data: Record<string, unknown>): unknown;
	/** True when the field's value is an array (a checkbox group, `<select multiple>`). */
	isArrayChoice(field: FormField): boolean;
};
const FORM_KIT_KEYS = ["parseHtmlForm", "spansText", "fieldQuestions", "defaultFormData", "choiceValue", "textValue", "fieldError", "formAnswers", "isArrayChoice"] as const;

/** The form rules in omp's modules, or undefined when one is missing (an omp before 18.18.3). */
export function formKit(m: OmpModule): FormKit | undefined {
	return FORM_KIT_KEYS.every(k => typeof m[k] === "function") ? (m as FormKit) : undefined;
}

/** The voice side of one ask form. */
export interface VoiceForm {
	/** One per named field: a choice field offers its enabled options by label, a text field none (custom text answers it). */
	questions: PendingQuestion[];
	/** Takes answers to some fields; the form's rules run on every field's final value (an unanswered one keeps its preset). */
	check: AskCheck;
	/** Accepted answers as the built-in ask returns a submitted form; unanswered fields keep their preselected values. */
	result(answers: AskAnswer[]): ToolResult;
}

/** The voice side of the form in `html`; undefined without a named field, or when two fields share a name (their data would collide). */
export function voiceForm(kit: FormKit, html: string): VoiceForm | undefined {
	const form = kit.parseHtmlForm(html);
	const fields = form.fields.filter(f => f.name);
	const byName = new Map(fields.map(f => [f.name, f]));
	if (fields.length === 0 || byName.size !== fields.length) return undefined;
	const asked = kit.fieldQuestions(form);
	const question = (f: FormField): string => asked.get(f) || f.name;
	// As the keyboard dialog lists options.
	const label = (o: FormOption): string => kit.spansText(o.label).replace(/\s+/g, " ").trim() || o.value;
	const valueOf = (f: FormField, a: AskAnswer): unknown => {
		if (f.kind === "text") return kit.textValue(f, a.custom ?? "");
		const checked = new Set(f.options.flatMap((o, i) => (!o.disabled && a.selected.includes(label(o)) ? [i] : [])));
		return kit.choiceValue(f, checked, a.custom);
	};
	// A text field's preset, unless it is a password (never spoken or sent to the app).
	const defaults = (f: FormField): string[] => {
		if (f.kind === "choice") return f.options.filter(o => o.checked && !o.disabled).map(label);
		return f.type !== "password" && typeof f.value === "string" && f.value.trim() ? [f.value] : [];
	};
	return {
		questions: fields.map(f => ({
			id: f.name,
			question: question(f),
			options: f.kind === "choice" ? f.options.filter(o => !o.disabled).map(label) : [],
			multi: f.kind === "choice" && kit.isArrayChoice(f),
			defaults: defaults(f),
			required: f.required === true,
		})),
		check: answers => {
			const preset = kit.defaultFormData(form);
			for (const f of fields) {
				const a = answers.find(x => x.id === f.name);
				if (a && f.kind === "choice" && a.custom !== undefined && !f.other) return `${question(f)} has no "Other" answer`;
				const error = kit.fieldError(f, a ? valueOf(f, a) : preset[f.name]);
				if (error) return `${question(f)}: ${error}`;
			}
			return undefined;
		},
		result: answers => {
			const data = kit.defaultFormData(form);
			for (const a of answers) {
				const f = byName.get(a.id);
				if (!f) continue;
				const value = valueOf(f, a);
				if (value === undefined) delete data[f.name];
				else data[f.name] = value;
			}
			return { content: [{ type: "text", text: `User answers:\n${JSON.stringify(data, null, 2)}` }], details: { answers: kit.formAnswers(form, data) } };
		},
	};
}

/** `voiceForm` for these params; undefined when anything about them is unexpected, so the native dialog still opens. */
function tryVoiceForm(kit: FormKit, params: AskParams): VoiceForm | undefined {
	try {
		return typeof params?.html === "string" ? voiceForm(kit, params.html) : undefined;
	} catch {
		return undefined;
	}
}

/** Longest wait for the native dialog to settle after we abort it. */
export const ABORT_SETTLE_MS = 10_000;

/**
 * One ask call: the native dialog (`invokeTool`, which runs the built-in ask) races a voice answer
 * through `hub`. Voice first → the native dialog is aborted (it closes; the turn continues) and the
 * voice answer comes back as the built-in ask returns a submitted form. Keyboard first → the native
 * result, unchanged. No `kit` (an omp without its form rules) or a form voice can't answer: the native
 * dialog alone. A bug here falls back to the native tool, without ever showing two dialogs at once.
 */
export async function runAsk(callId: string, params: AskParams, signal: AbortSignal | undefined, invokeTool: InvokeTool, hub: Hub, kit: FormKit | undefined): Promise<unknown> {
	// Aborted while queued: the native tool handles the cancel; no voice ask is opened for it.
	const form = kit && !signal?.aborted ? tryVoiceForm(kit, params) : undefined;
	if (!form) return invokeTool(params, { signal });
	const ac = new AbortController();
	const onOuterAbort = () => ac.abort(signal?.reason);
	signal?.addEventListener("abort", onOuterAbort, { once: true });
	const native = invokeTool(params, { signal: ac.signal }).then(
		r => ({ src: "native" as const, r }),
		(e: unknown) => ({ src: "native-error" as const, e }),
	);
	let nativeFailed = false;
	try {
		const voice = hub.openAsk(callId, form.questions, form.check).then(answers => ({ src: "voice" as const, answers }));
		const first = await Promise.race([native, voice]);
		if (first.src === "voice") {
			ac.abort();
			await settled(native);
			return form.result(first.answers);
		}
		if (first.src === "native-error") {
			nativeFailed = true;
			throw first.e;
		}
		return first.r;
	} catch (e) {
		if (nativeFailed) throw e; // the native tool's own error (cancel, outer abort) passes through
		hub.closeAsk(callId); // the fallback takes keyboard answers only
		// Close this call's first native dialog before any second one; keep a keyboard answer that already arrived.
		ac.abort();
		const s = await settled(native);
		if (s.src === "native") return s.r;
		if (s.src === "native-timeout") throw e; // the first dialog may still be open: never open a second
		return invokeTool(params, { signal });
	} finally {
		signal?.removeEventListener("abort", onOuterAbort);
		hub.closeAsk(callId);
	}
}

/** `native` once it settles, or `native-timeout` after ABORT_SETTLE_MS. */
async function settled<T>(native: Promise<T>): Promise<T | { src: "native-timeout" }> {
	const { promise: limit, resolve } = Promise.withResolvers<{ src: "native-timeout" }>();
	const timer = setTimeout(() => resolve({ src: "native-timeout" }), ABORT_SETTLE_MS);
	try {
		return await Promise.race([native, limit]);
	} finally {
		clearTimeout(timer);
	}
}

// ---- the composer prediction -------------------------------------------------------------------

/** omp's composer editor, as far as the bridge reads it. omp sets `predictions` on whatever editor it shows. */
export type ComposerEditor = {
	getText(): string;
	predictions?: () => readonly string[] | undefined;
	/** omp's Enter: expands paste chips, clears the editor, then calls `onSubmit` with the text. */
	submit?(): void;
	/** omp's submit handler (slash commands, prompts, `!` bash); set by the interactive mode. */
	onSubmit?: (text: string) => unknown;
	/** Images pasted into the input box, waiting to be sent. */
	pendingImages?: readonly unknown[];
	disableSubmit?: boolean;
};
export type EditorFactory = (tui: unknown, theme: unknown, keybindings: unknown) => unknown;
export type EditorUi = { setEditorComponent?(factory: EditorFactory | undefined): void; getEditorComponent?(): EditorFactory | undefined };
/** omp's `CustomEditor` class: the built-in editor is `new CustomEditor(theme)`. */
export type EditorClass = new (theme: unknown) => ComposerEditor;

/**
 * omp keeps the composer prediction only in its interactive UI, where it hands it to the editor. The one way an
 * extension reaches the editor is an editor factory, so this installs one whose first call returns the editor
 * already on screen: omp re-applies its wiring to that same editor, which leaves it as it was (a new editor would
 * lose the paste chips and image links omp sets up only once). The factory keeps the TUI, so the editor on screen
 * can be found again later. A later call (another extension wrapping this factory) gets what omp would have made:
 * the previous factory's editor, else a new `CustomEditor`.
 *
 * Returns a function that finds the editor on screen, or undefined when this UI never calls the factory (RPC and
 * headless modes). Throws when no editor is on screen; omp then leaves the editor untouched. `onTui` gets the TUI
 * once it is known (the screen endpoints read it).
 */
export function watchComposer(ui: EditorUi, CustomEditor: EditorClass, onTui?: (tui: unknown) => void): (() => ComposerEditor | undefined) | undefined {
	if (typeof ui.setEditorComponent !== "function" || typeof ui.getEditorComponent !== "function") return undefined;
	const prev = ui.getEditorComponent();
	let tui: unknown;
	ui.setEditorComponent((t, theme, keybindings) => {
		if (tui !== undefined) return prev ? prev(t, theme, keybindings) : new CustomEditor(theme);
		const live = findEditor(t, CustomEditor);
		if (!live) throw new Error("no composer editor on screen");
		tui = t;
		onTui?.(t);
		return live;
	});
	if (tui === undefined) return undefined;
	return () => findEditor(tui, CustomEditor);
}

/** The composer editor in the TUI: the focused component when it is one, else the first in the component tree. */
function findEditor(tui: unknown, CustomEditor: EditorClass): ComposerEditor | undefined {
	const focused = tui && typeof tui === "object" && "getFocused" in tui && typeof tui.getFocused === "function" ? tui.getFocused() : undefined;
	if (focused instanceof CustomEditor) return focused;
	const seen = new Set<unknown>();
	const stack: unknown[] = [tui];
	while (stack.length > 0) {
		const c = stack.pop();
		if (c instanceof CustomEditor) return c;
		if (!c || typeof c !== "object" || seen.has(c)) continue;
		seen.add(c);
		const children = "children" in c ? c.children : undefined;
		if (Array.isArray(children)) for (let i = children.length - 1; i >= 0; i--) stack.push(children[i]);
	}
	return undefined;
}

/** The prediction choices while the composer is empty; [] otherwise. */
function predictionOf(editor: ComposerEditor | undefined): string[] {
	if (!editor || editor.getText() !== "") return [];
	const choices = editor.predictions?.();
	return Array.isArray(choices) ? choices.filter((c): c is string => typeof c === "string" && c.trim() !== "") : [];
}

// ---- the prompt queue --------------------------------------------------------------------------

/** omp's AgentSession, as far as the queue endpoints use it. */
export type QueueSession = {
	/** Texts of the user's queued prompts; the first `liveSteered` steers are already going to the model. */
	getQueuedMessages(): { steering?: readonly string[]; followUp?: readonly string[]; liveSteered?: number };
	/** Drops the first queued prompt of that kind with that text (and its hidden companions); false when none. */
	removeQueuedMessage?(text: string, kind: "steering" | "followUp"): boolean;
	/** Drops exactly this queued message object (and its hidden companions); false when it isn't queued. */
	withdrawQueuedMessage?(message: unknown): boolean;
	/** Drops every queued user prompt (and its hidden companions); omp's own messages stay. */
	clearQueue?(): unknown;
	agent?: {
		peekLiveSteeredMessages?(): readonly unknown[];
		peekSteeringQueue?(): readonly unknown[];
		peekFollowUpQueue?(): readonly unknown[];
	};
};
/** A prompt omp's TUI holds back while it compacts, sent once compaction ends. */
type HeldPrompt = { text?: unknown; mode?: unknown; images?: readonly unknown[] };
/** omp's interactive mode, as far as the queue endpoints use it. */
export type QueueHost = {
	session: QueueSession;
	compactionQueuedMessages?: HeldPrompt[];
	updatePendingMessagesDisplay?(): void;
};

/**
 * omp gives extensions only `hasPendingMessages()`; the queue itself lives on the session the interactive mode holds.
 * Some of omp's TUI components keep that mode in a public `mode` field (the status row above the input box, the todo
 * list, the dock pills), so it is found in the component tree. Undefined when none is there (not the TUI, another omp).
 */
export function findQueueHost(tui: unknown): QueueHost | undefined {
	const seen = new Set<unknown>();
	const stack: unknown[] = [tui];
	while (stack.length > 0) {
		const c = stack.pop();
		if (!c || typeof c !== "object" || seen.has(c)) continue;
		seen.add(c);
		const mode = "mode" in c ? c.mode : undefined;
		if (isQueueHost(mode)) return mode;
		const children = "children" in c ? c.children : undefined;
		if (Array.isArray(children)) for (let i = children.length - 1; i >= 0; i--) stack.push(children[i]);
	}
	return undefined;
}

function isQueueHost(value: unknown): value is QueueHost {
	if (!value || typeof value !== "object" || !("session" in value)) return false;
	const session = value.session;
	return !!session && typeof session === "object" && "getQueuedMessages" in session && typeof session.getQueuedMessages === "function";
}

/**
 * A queued item and where it lives: in the session's queue (`live`: already going to the model; `message`: omp's own
 * message object, when its lists line up with its texts) or held by the TUI (`held`: its place in that list).
 */
type Located = { item: QueueItem; held: number | undefined; live: boolean; message?: unknown };

/** omp's test for a queued message the user sent (`session/queued-messages.ts`, `lf`). */
function userQueued(m: unknown): boolean {
	if (!m || typeof m !== "object") return false;
	const { role, attribution, display } = m as { role?: unknown; attribution?: unknown; display?: unknown };
	if (attribution === "agent") return false;
	return role === "user" || (role === "custom" && attribution === "user" && display !== false);
}

function imagesIn(m: unknown): number {
	const content = m && typeof m === "object" && "content" in m ? m.content : undefined;
	return Array.isArray(content) ? content.filter(p => p && typeof p === "object" && p.type === "image").length : 0;
}

/** The user's queued messages, when they line up with omp's texts; else undefined. */
function userMessages(raw: readonly unknown[] | undefined, texts: readonly string[]): readonly unknown[] | undefined {
	const users = (raw ?? []).filter(userQueued);
	return users.length === texts.length ? users : undefined;
}

function locate(host: QueueHost): Located[] {
	const q = host.session.getQueuedMessages();
	const steering = Array.isArray(q?.steering) ? q.steering.map(String) : [];
	const followUp = Array.isArray(q?.followUp) ? q.followUp.map(String) : [];
	const live = typeof q?.liveSteered === "number" ? q.liveSteered : 0;
	const agent = host.session.agent;
	let steerMessages: readonly unknown[] | undefined;
	let followMessages: readonly unknown[] | undefined;
	try {
		steerMessages = userMessages([...(agent?.peekLiveSteeredMessages?.() ?? []), ...(agent?.peekSteeringQueue?.() ?? [])], steering);
		followMessages = userMessages(agent?.peekFollowUpQueue?.(), followUp);
	} catch {}
	const held = Array.isArray(host.compactionQueuedMessages) ? host.compactionQueuedMessages : [];
	const out: Located[] = [];
	const add = (text: string, kind: QueueKind, images: number, place: Omit<Located, "item">): void => {
		out.push({ item: { index: out.length, text, kind, images }, ...place });
	};
	steering.forEach((text, i) => add(text, "steer", imagesIn(steerMessages?.[i]), { held: undefined, live: i < live, message: steerMessages?.[i] }));
	held.forEach((h, i) => h?.mode === "steer" && add(str(h.text), "steer", h.images?.length ?? 0, { held: i, live: false }));
	followUp.forEach((text, i) => add(text, "followUp", imagesIn(followMessages?.[i]), { held: undefined, live: false, message: followMessages?.[i] }));
	held.forEach((h, i) => h?.mode !== "steer" && add(str(h.text), "followUp", h.images?.length ?? 0, { held: i, live: false }));
	return out;
}

/** The prompts waiting in the session, in the order omp delivers them, as its TUI lists them. */
export function readQueue(host: QueueHost): QueueItem[] {
	return locate(host).map(l => l.item);
}

/** Removes exactly the prompt at `index` when its text is still `text`; a string says why not. */
export function removeQueued(host: QueueHost, index: number, text: string): true | string {
	const all = locate(host);
	const hit = all[index];
	if (!hit || hit.item.text !== text) return "the queue changed";
	if (hit.live) return "that prompt is already on its way to the model";
	if (hit.held !== undefined) {
		const held = host.compactionQueuedMessages ?? [];
		if (str(held[hit.held]?.text) !== text) return "the queue changed";
		host.compactionQueuedMessages = held.filter((_, i) => i !== hit.held);
		host.updatePendingMessagesDisplay?.();
		return true;
	}
	if (hit.message !== undefined && typeof host.session.withdrawQueuedMessage === "function") {
		return host.session.withdrawQueuedMessage(hit.message) ? true : "the queue changed";
	}
	if (typeof host.session.removeQueuedMessage !== "function") throw new HttpError(422, "this omp can't remove a queued prompt");
	// By text omp drops the first waiting prompt of that kind with it, which must be this one.
	const twin = all.slice(0, index).some(l => l.held === undefined && !l.live && l.item.kind === hit.item.kind && l.item.text === text);
	if (twin) return "an earlier queued prompt has the same text; remove that one first";
	return host.session.removeQueuedMessage(text, hit.item.kind === "steer" ? "steering" : "followUp") ? true : "the queue changed";
}

/** Drops every prompt still waiting (a steer already going to the model stays). */
export function clearQueued(host: QueueHost): void {
	if (typeof host.session.clearQueue !== "function") throw new HttpError(422, "this omp can't clear its queue");
	host.session.clearQueue();
	if ((host.compactionQueuedMessages?.length ?? 0) > 0) {
		host.compactionQueuedMessages = [];
		host.updatePendingMessagesDisplay?.();
	}
}

// ---- the model ---------------------------------------------------------------------------------

/** An omp model, as far as the bridge reads it. */
export type OmpModel = {
	provider: string;
	id: string;
	name?: string;
	api?: string;
	identity?: { class?: string };
	reasoning?: boolean;
	thinking?: { efforts?: readonly string[] };
};
/** omp's model registry (`ctx.modelRegistry`), as far as the bridge uses it. */
export type ModelRegistry = { getAll?(): OmpModel[]; getAvailable?(): OmpModel[]; find?(provider: string, id: string): OmpModel | undefined };

export function modelInfo(m: OmpModel): ModelInfo {
	return { provider: m.provider, id: m.id, name: m.name || m.id };
}

/** The thinking levels `m` takes, lowest first: "off", then its efforts (omp's own rule); just "off" if it can't think. */
export function levelsOf(m: OmpModel | undefined): string[] {
	const efforts = m?.reasoning ? (m.thinking?.efforts ?? []) : [];
	return ["off", ...THINKING_LEVELS.filter(l => l !== "off" && efforts.includes(l))];
}

/**
 * The model `provider`/`id` names in `registry`, with whether it can be used. Without a provider: the one usable model
 * with that id (else the one model omp knows with it); "ambiguous" when several providers offer it.
 */
export function findModel(registry: ModelRegistry | undefined, provider: string | undefined, id: string): OmpModel | "unknown" | "ambiguous" {
	if (provider !== undefined) return registry?.find?.(provider, id) ?? "unknown";
	for (const list of [registry?.getAvailable?.() ?? [], registry?.getAll?.() ?? []]) {
		const hits = list.filter(m => m.id === id);
		if (new Set(hits.map(m => m.provider)).size > 1) return "ambiguous";
		if (hits[0]) return hits[0];
	}
	return "unknown";
}

// ---- session state, modes, composer, commands, approvals ---------------------------------------

/**
 * The service-tier family omp's `/fast` toggles for `m` (omp 18.18.5 `Ub`): OpenAI and Codex, Anthropic (its
 * messages API), Google, or OpenRouter's upstream family. Undefined when the model has no tier control.
 */
export function tierFamily(m: OmpModel | undefined): string | undefined {
	if (!m) return undefined;
	if (m.provider === "openrouter") {
		const c = m.identity?.class;
		return c === "anthropic" ? "anthropic" : c === "gemini" ? "google" : c === "openai" ? "openai" : undefined;
	}
	if (m.provider === "openai" || m.provider === "openai-codex") return "openai";
	if (m.api === "anthropic-messages") return "anthropic";
	if (m.provider === "google" || m.provider === "google-vertex") return "google";
	return undefined;
}

/** True when the family's tier is a fast one (what `/fast` sets). */
function isFast(tiers: Record<string, unknown> | undefined, family: string): boolean {
	const t = tiers?.[family];
	return t === "priority" || t === "ultrafast";
}

/** omp's async-job snapshot (`ctx.getAsyncJobSnapshot()`), as far as the bridge reads it. */
type JobSnapshot = { running?: readonly OmpJob[]; recent?: readonly OmpJob[] } | null;
type OmpJob = { id?: unknown; label?: unknown; intent?: unknown; type?: unknown; status?: unknown };

/** Running jobs first, then the recent ones; the label is the job's label, else its intent, else its type. */
export function jobsOf(snapshot: JobSnapshot | undefined): JobInfo[] {
	const jobs = [...(snapshot?.running ?? []), ...(snapshot?.recent ?? [])];
	const seen = new Set<string>();
	const out: JobInfo[] = [];
	for (const j of jobs) {
		const id = str(j?.id);
		if (!id || seen.has(id)) continue;
		seen.add(id);
		out.push({ id, label: str(j.label) || str(j.intent) || str(j.type), status: str(j.status) || "unknown" });
	}
	return out;
}

/** omp's command lists: built-ins (`BUILTIN_SLASH_COMMANDS`), `pi.getCommands()` and file commands. */
type OmpCommand = { name?: unknown; description?: unknown; aliases?: unknown; source?: unknown };

/**
 * Every slash command once, in omp's own precedence (its RPC `get_available_commands`): built-ins, then skills,
 * extension commands, prompt commands, and file commands; a name or alias already taken is skipped.
 */
export function commandList(builtins: readonly OmpCommand[], registered: readonly OmpCommand[], files: readonly OmpCommand[]): CommandInfo[] {
	const out: CommandInfo[] = [];
	const taken = new Set<string>();
	const add = (c: OmpCommand, source: string): void => {
		const name = str(c?.name).replace(/^\//, "");
		if (!name || taken.has(name)) return;
		const aliases = Array.isArray(c.aliases) ? c.aliases.filter((a): a is string => typeof a === "string" && a !== "" && !taken.has(a)) : [];
		taken.add(name);
		for (const a of aliases) taken.add(a);
		out.push({ name, description: str(c.description).replace(/\s+/g, " ").trim(), source, aliases });
	};
	for (const c of builtins) add(c, "builtin");
	const order = ["skill", "extension", "prompt"];
	for (const kind of order) for (const c of registered) if (str(c?.source) === kind) add(c, kind);
	for (const c of registered) if (!order.includes(str(c?.source))) add(c, str(c?.source) || "extension");
	for (const c of files) add(c, "file");
	return out;
}

/** omp's tool-approval dialog request (`ui.approve`), as far as the bridge passes it on. */
export type ApproveRequest = { full?: string; compact?: string; session?: string; grants?: unknown[] };
export type ApproveOptions = { signal?: AbortSignal; [key: string]: unknown };
/** omp's `ui.approve`: "once", "session", "deny" or a grant. */
export type ApproveFn = (request: ApproveRequest, opts?: ApproveOptions) => Promise<unknown>;

/**
 * Voice answers for omp's tool-approval dialog. omp asks through `ctx.ui.approve` (read at call time), right after
 * `tool_approval_requested`; `wrap` returns a replacement that races the dialog against a voice answer, as the
 * ask wrapper does: voice first → the dialog is aborted and closes, and omp gets "once" or "deny". The dialog's
 * request doesn't name the tool call, so a voice answer is taken only while exactly one approval is open and
 * exactly one dialog is up; anything else stays on the keyboard.
 */
export class ApprovalGate {
	#dialogs: Array<{ decide(answer: "once" | "deny"): void }> = [];

	wrap(original: ApproveFn): ApproveFn {
		return async (request, opts) => {
			const ac = new AbortController();
			const outer = opts?.signal;
			const signal = outer ? AbortSignal.any([outer, ac.signal]) : ac.signal;
			const { promise: voice, resolve } = Promise.withResolvers<"once" | "deny">();
			const entry = { decide: resolve };
			this.#dialogs.push(entry);
			const native = original(request, { ...opts, signal }).then(
				r => ({ src: "native" as const, r }),
				(e: unknown) => ({ src: "error" as const, e }),
			);
			try {
				const first = await Promise.race([native, voice.then(answer => ({ src: "voice" as const, answer }))]);
				if (first.src === "voice") {
					ac.abort();
					await settled(native);
					return first.answer;
				}
				if (first.src === "error") throw first.e;
				return first.r;
			} finally {
				const i = this.#dialogs.indexOf(entry);
				if (i >= 0) this.#dialogs.splice(i, 1);
			}
		};
	}

	/** True once answered; a string says why it can't be (409). `open`: the approvals omp reported as waiting. */
	answer(toolCallId: string, decision: ApprovalDecision, open: readonly PendingApproval[]): true | string {
		if (!open.some(a => a.toolCallId === toolCallId)) return "that approval is not open";
		if (open.length !== 1 || this.#dialogs.length !== 1) return "more than one approval is open; answer them on the keyboard";
		this.#dialogs[0].decide(decision === "approve" ? "once" : "deny");
		return true;
	}
}

// ---- the screen: what has the keyboard in omp's TUI, operated in-process ----------------------
//
// omp 18.18.5 (`packages/tui/src/tui.ts`): `tui.getFocused()` is the component keys go to; `tui.overlayStack` holds
// `{ component, options, hidden }` entries, bottom first, shown unless hidden or `options.visible(cols, rows)` says
// no. Selectors either replace the editor in its slot (/tree, ui.select/confirm/input, the ask form, approvals) or
// are overlays (/model, /switch, /settings, /resume, /context, plan review); either way they take the focus. Their
// items and highlight are private, but each describes itself for Tern's native view (`describe(cx)`: a tree of
// `{ k, p, c, key }` nodes, components inside described in turn; a `list` node's `selected` is the key of its
// highlighted `item`), and `tui.injectDebugInput(data)` runs a key through omp's whole input path (input listeners,
// then the focused component's `handleInput`), as omp's own debug server does. No OS input is involved.

export type ScreenKind = "editor" | "select" | "form" | "confirm" | "input" | "panel" | "other";
export interface ScreenItem {
	label: string;
	description?: string;
	/** The highlighted row. */
	selected?: boolean;
}
/** One component with the keyboard, or an overlay. */
export interface ScreenView {
	kind: ScreenKind;
	title?: string;
	/** The rows a list offers, as shown (filtered). */
	items?: ScreenItem[];
	/** The highlighted row's index in `items`. */
	index?: number;
	/** The editor's text, a text question's answer, a list's filter, or a form's focused field. */
	text?: string;
	/** omp's role for it ("omp.overlay.hook-select"), else its class name (minified in omp's binary). */
	component?: string;
	/** What it shows, without colours, trimmed (everything but the editor and lists). */
	lines?: string[];
}
/** `GET /v1/screen`. */
export interface ScreenState {
	focus: ScreenView | null;
	/** Visible overlays, the topmost last. */
	overlays: ScreenView[];
	/** The keys the focused component lists ("up/down navigate · enter select · esc cancel"). */
	hint?: string;
}
export const SCREEN_ACTIONS = ["up", "down", "pageUp", "pageDown", "select", "enter", "escape", "tab", "backspace", "type"] as const;
export type ScreenAction = (typeof SCREEN_ACTIONS)[number];
/** The row `select` chooses (or, with `resolve`, would choose). */
export type ScreenRow = { index: number; label: string; description?: string };
/**
 * `POST /v1/screen`. `select` with `resolve` only says which row it would choose; with `expect` it chooses only
 * that row (409 when the list changed since).
 */
export type ScreenRequest = {
	action: ScreenAction;
	index?: number;
	label?: string;
	text?: string;
	resolve?: boolean;
	expect?: { index: number; label: string };
};
/** omp's TUI, as far as the screen endpoints use it. */
export type ScreenTui = {
	getFocused?(): unknown;
	overlayStack?: ReadonlyArray<{ component?: unknown; hidden?: boolean; options?: { visible?(cols: number, rows: number): boolean } }>;
	injectDebugInput?(data: string): void;
	requestRender?(): void;
	terminal?: { columns?: number; rows?: number };
};
/** What `operateScreen` works on. */
export type ScreenControl = {
	tui: ScreenTui;
	/** The composer editor, when found. */
	composer: unknown;
	/** The input box holds text or pasted images. */
	draft: boolean;
	/** The dialog omp waits on ("a question", "a plan review", "an approval"); null when none. */
	dialog: string | null;
	/** Lets omp's handlers run (some are async) before the screen is read back. */
	settle(): Promise<void>;
};
/** What `dialog` of `ScreenControl` says for omp's open dialogs. */
export function openDialog(p: Pending): string | null {
	return p.ask ? "a question" : p.planReview ? "a plan review" : p.approvals.length > 0 ? "an approval" : null;
}
/** The input each key action sends: omp's own debug-server key table. */
export const SCREEN_KEYS = { up: "\x1b[A", down: "\x1b[B", pageUp: "\x1b[5~", pageDown: "\x1b[6~", enter: "\r", escape: "\x1b", tab: "\t", backspace: "\x7f" } as const;
/** How long `POST /v1/screen` lets omp's handlers run before it reads the screen back. */
export const SCREEN_SETTLE_MS = 150;
const MAX_NODES = 5_000;
const MAX_LINES = 60;

type NativeNode = { k: string; p?: Record<string, unknown>; c?: readonly unknown[]; key?: string };
type Cx = { cols: number; reduceMotion: boolean; dark: boolean; hour12: boolean; supports(kind: string): boolean; feature(name: string): boolean; sameVocabulary(): boolean };
type Component = {
	describe?(cx: Cx): unknown;
	render?(width: number): readonly string[];
	handleInput?(data: string): void;
	nativeRole?: unknown;
	nativeOverlay?: { role?: unknown };
	debugKind?: unknown;
	title?: unknown;
	data?: unknown;
	debugState?(): unknown;
	getText?(): string;
};

const isNode = (v: unknown): v is NativeNode => typeof v === "object" && v !== null && typeof (v as { k?: unknown }).k === "string";
// omp's own escape-sequence pattern (`native/spans.ts`).
const ANSI = /\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[P_^X][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;
const oneLine = (s: string): string => s.replace(ANSI, "").replace(/\s+/g, " ").trim();

function describeTree(c: unknown, cx: Cx): NativeNode | undefined {
	const describe = (c as Component | null)?.describe;
	if (typeof describe !== "function") return undefined;
	try {
		const node = describe.call(c, cx);
		return isNode(node) ? node : undefined;
	} catch {
		return undefined;
	}
}

/** A node's children; components among them described in turn. */
function childNodes(n: NativeNode, cx: Cx): NativeNode[] {
	const out: NativeNode[] = [];
	for (const child of n.c ?? []) {
		const node = isNode(child) ? child : describeTree(child, cx);
		if (node) out.push(node);
	}
	return out;
}

/** Every node, depth first, the root first (at most MAX_NODES); `parents` gets each node's parent. */
function walkNodes(root: NativeNode, cx: Cx, parents?: Map<NativeNode, NativeNode>): NativeNode[] {
	const out: NativeNode[] = [];
	const stack = [root];
	while (stack.length > 0 && out.length < MAX_NODES) {
		const n = stack.pop() as NativeNode;
		out.push(n);
		const children = childNodes(n, cx);
		for (let i = children.length - 1; i >= 0; i--) {
			parents?.set(children[i], n);
			stack.push(children[i]);
		}
	}
	return out;
}

/** The rows of a yes/no question, as said in search form. */
const YES_NO_ROWS: Record<string, "yes" | "no"> = {
	yes: "yes",
	ok: "yes",
	okay: "yes",
	confirm: "yes",
	allow: "yes",
	approve: "yes",
	continue: "yes",
	no: "no",
	cancel: "no",
	deny: "no",
	reject: "no",
	abort: "no",
};
/** Rows of a yes/no question: two to four, each a yes or a no ("Yes", "No"; "OK", "Cancel"), both kinds there. */
function isYesNo(labels: readonly string[]): boolean {
	const answers = labels.map(l => YES_NO_ROWS[searchForm(l)]);
	return answers.length >= 2 && answers.length <= 4 && answers.every(a => a === "yes" || a === "no") && answers.includes("yes") && answers.includes("no");
}

/** The text of spans (`{ t }` runs) or a string. */
function spansText(v: unknown): string {
	if (typeof v === "string") return v;
	if (!Array.isArray(v)) return "";
	return v.map(s => (typeof s === "string" ? s : typeof s?.t === "string" ? s.t : "")).join("");
}

/** A text-like node's text: `text`, `spans` or `label`, else its children's. */
function nodeText(n: NativeNode, cx: Cx, depth = 0): string {
	const own = str(n.p?.text) || spansText(n.p?.spans) || spansText(n.p?.label);
	if (own || depth > 6) return own;
	return childNodes(n, cx)
		.map(c => nodeText(c, cx, depth + 1))
		.filter(Boolean)
		.join(" ");
}

/** The keys row omp shows under a dialog (`omp.overlay.hints`): "up/down navigate · enter select · esc cancel". */
function hintText(hints: NativeNode, cx: Cx): string {
	return childNodes(hints, cx)
		.map(group => {
			const parts = childNodes(group, cx);
			const keys = parts.filter(p => p.k === "kbd").map(p => (Array.isArray(p.p?.keys) ? p.p.keys.join("+") : ""));
			const label = oneLine(parts.filter(p => p.k !== "kbd").map(p => nodeText(p, cx)).join(" "));
			return [keys.filter(Boolean).join("/"), label].filter(Boolean).join(" ");
		})
		.filter(Boolean)
		.join(" · ");
}

/** What the component shows, without escapes; blank runs collapsed, at most MAX_LINES lines. */
function renderLines(c: Component, cols: number): string[] | undefined {
	if (typeof c.render !== "function") return undefined;
	let rows: readonly string[];
	try {
		rows = c.render(cols);
	} catch {
		return undefined;
	}
	const lines: string[] = [];
	for (const row of Array.isArray(rows) ? rows : []) {
		const line = String(row).replace(ANSI, "").trimEnd();
		if (line === "" && (lines.length === 0 || lines.at(-1) === "")) continue;
		lines.push(line.length > 400 ? `${line.slice(0, 400)}…` : line);
		if (lines.length >= MAX_LINES) break;
	}
	while (lines.at(-1) === "") lines.pop();
	return lines.length > 0 ? lines : undefined;
}

/** One component as `ScreenView`, with the hint it shows. */
export function describeComponent(c: unknown, composer: unknown, cols: number): { view: ScreenView; hint?: string } {
	const comp = (c ?? {}) as Component;
	// Supporting no special kind makes components describe themselves with plain lists, items and text.
	const cx: Cx = { cols, reduceMotion: true, dark: true, hour12: false, supports: () => false, feature: () => false, sameVocabulary: () => false };
	const root = describeTree(comp, cx);
	const role = str(root?.p?.role) || str(comp.nativeRole) || str(comp.nativeOverlay?.role);
	const component = role || str(comp.debugKind) || str(comp.constructor?.name) || undefined;
	if (c === composer && typeof comp.getText === "function") {
		return { view: { kind: "editor", text: comp.getText(), ...(component ? { component } : {}) } };
	}
	const parents = new Map<NativeNode, NativeNode>();
	const nodes = root ? walkNodes(root, cx, parents) : [];
	const titleNode = nodes.find(n => str(n.p?.role).endsWith(".title"));
	const title = oneLine(spansText(root?.p?.head) || str(root?.p?.title) || (titleNode ? nodeText(titleNode, cx) : "") || str(comp.title));
	const rowLabel = (r: NativeNode): string => oneLine(spansText(r.p?.label) || nodeText(r, cx));
	// The row list: a yes/no question at any depth first (/resume asks "Delete session?" inside its own overlay),
	// else a list of items, the one with a highlighted row first (an ask form wraps its body in a list of one stack,
	// and has a list per question); else an empty list (a search matching nothing).
	const lists = nodes.filter(n => n.k === "list").map(n => ({ node: n, rows: childNodes(n, cx).filter(r => r.k === "item") }));
	const full = lists.filter(l => l.rows.length > 0);
	const yesNo = full.find(l => isYesNo(l.rows.map(rowLabel)));
	const chosen = yesNo ?? full.find(l => l.node.p?.selected != null && l.rows.some(r => r.key === l.node.p?.selected)) ?? full[0] ?? lists[0];
	const list = chosen?.node;
	let items: ScreenItem[] | undefined;
	let index: number | undefined;
	if (chosen && list) {
		const rows = chosen.rows;
		const selected = list.p?.selected;
		items = rows.map(r => {
			const label = rowLabel(r);
			const description = oneLine(spansText(r.p?.detail));
			const on = r.key !== undefined && r.key === selected;
			return { label, ...(description ? { description } : {}), ...(on ? { selected: true } : {}) };
		});
		const at = items.findIndex(i => i.selected);
		if (at >= 0) index = at;
	}
	const input = nodes.find(n => n.k === "input");
	const hints = nodes.find(n => n.p?.role === "omp.overlay.hints");
	const form = role.startsWith("omp.ask") || role.startsWith("omp.form") || (typeof comp.data === "function" && typeof comp.debugState === "function");
	// A yes/no question's own text: what stands beside its rows (not the keys row).
	const parent = yesNo ? parents.get(yesNo.node) : undefined;
	const question = parent
		? oneLine(
				nodes
					.filter(n => parents.get(n) === parent && n !== yesNo?.node && n !== hints)
					.map(n => nodeText(n, cx))
					.join(" "),
			)
		: "";
	const kind: ScreenKind =
		role === "omp.overlay.approval"
			? "confirm"
			: form
				? "form"
				: yesNo
					? "confirm"
					: role === "omp.overlay.hook-input" || role === "omp.overlay.hook-editor" || (input && !items)
						? "input"
						: list
							? "select"
							: root
								? "panel"
								: "other";
	let text: string | undefined;
	if (kind === "input") text = str(input?.p?.text);
	else if (kind === "select" && list) text = str(list.p?.filter) || undefined;
	else if (kind === "confirm" && question) text = question;
	else if (kind === "form") {
		try {
			const state = comp.debugState?.();
			if (state && typeof state === "object" && "focus" in state && typeof state.focus === "string") text = state.focus;
		} catch {}
	}
	const lines = kind === "select" ? undefined : renderLines(comp, cols);
	const view: ScreenView = {
		kind,
		...(kind === "confirm" && question ? { title: question } : title ? { title } : {}),
		...(items ? { items } : {}),
		...(index !== undefined ? { index } : {}),
		...(text !== undefined ? { text } : {}),
		...(component ? { component } : {}),
		...(lines ? { lines } : {}),
	};
	const hint = hints ? hintText(hints, cx) : "";
	return hint ? { view, hint } : { view };
}

function screenSize(tui: ScreenTui): { cols: number; rows: number } {
	return { cols: Math.max(20, Number(tui.terminal?.columns) || 100), rows: Math.max(5, Number(tui.terminal?.rows) || 40) };
}

/** `GET /v1/screen` from the TUI. */
export function readScreen(tui: ScreenTui, composer: unknown): ScreenState {
	const { cols, rows } = screenSize(tui);
	const focused = tui.getFocused?.();
	const f = focused ? describeComponent(focused, composer, cols) : undefined;
	const overlays: ScreenView[] = [];
	for (const entry of tui.overlayStack ?? []) {
		let shown = Boolean(entry?.component) && entry.hidden !== true;
		try {
			if (shown && entry.options?.visible?.(cols, rows) === false) shown = false;
		} catch {}
		if (shown) overlays.push(describeComponent(entry.component, composer, cols).view);
	}
	return { focus: f?.view ?? null, overlays, ...(f?.hint ? { hint: f.hint } : {}) };
}

/**
 * `POST /v1/screen`: the action on the focused component, then the screen (`select` with `resolve`: the row it
 * would choose, nothing done). Throws an HttpError (400, 409). Refused: everything while omp waits on a question,
 * plan review or approval (they are answered through their own endpoints); everything but paging while the
 * composer has the keyboard (Escape there stops a working turn); typing and Backspace while it holds a draft;
 * Backspace in a list whose filter is empty (/resume deletes the highlighted session on it).
 */
export async function operateScreen(ctl: ScreenControl, request: ScreenRequest): Promise<ScreenState | ScreenRow> {
	const { tui } = ctl;
	const focused = tui.getFocused?.();
	if (!focused) throw new HttpError(409, "nothing on omp's screen has the keyboard");
	const { action } = request;
	if (ctl.dialog) throw new HttpError(409, `omp has ${ctl.dialog} open; answer it by voice`);
	if (focused === ctl.composer && action !== "pageUp" && action !== "pageDown") {
		throw new HttpError(409, "the input box has the keyboard; change it with the input box endpoints");
	}
	if (ctl.draft && (action === "type" || action === "backspace")) {
		throw new HttpError(409, "the input box holds a draft, and typing here could land in it");
	}
	const { cols } = screenSize(tui);
	const now = (): ScreenView => describeComponent(tui.getFocused?.(), ctl.composer, cols).view;
	if (action === "backspace") {
		const view = now();
		if (view.items && (view.kind === "confirm" || !view.text)) throw new HttpError(409, "the list's filter is empty, and Backspace there can delete the highlighted row");
	}
	const row = action === "select" ? resolveRow(now(), request) : undefined;
	if (row && request.resolve) return row;
	if (row && request.expect && (request.expect.index !== row.index || request.expect.label !== row.label)) {
		throw new HttpError(409, "the list changed; say it again");
	}
	const press = (data: string): void => {
		if (typeof tui.injectDebugInput === "function") {
			tui.injectDebugInput(data);
			return;
		}
		const target = tui.getFocused?.() as Component | undefined;
		if (typeof target?.handleInput !== "function") throw new HttpError(400, "that part of omp's screen doesn't take keys");
		target.handleInput(data);
		tui.requestRender?.();
	};
	if (action === "type") {
		for (const ch of request.text ?? "") press(ch);
	} else if (action === "select") {
		if (row) selectRow(ctl, row, press);
	} else {
		press(SCREEN_KEYS[action]);
	}
	await ctl.settle();
	return readScreen(tui, ctl.composer);
}

/** The row `select` chooses in `view`: the index given, else the best label match, else the highlighted row. */
function resolveRow(view: ScreenView, request: ScreenRequest): ScreenRow {
	const items = view.items ?? [];
	if (items.length === 0) throw new HttpError(400, "there is nothing to select here");
	let target: number;
	if (request.index !== undefined) {
		if (request.index >= items.length) throw new HttpError(400, `there ${items.length === 1 ? "is 1 row" : `are ${items.length} rows`}`);
		target = request.index;
	} else if (request.label !== undefined) {
		const found = matchLabel(items, request.label);
		if (typeof found === "string") throw new HttpError(400, found);
		target = found;
	} else {
		if (view.index === undefined) throw new HttpError(400, "no row is highlighted; give an index or a label");
		target = view.index;
	}
	const { label, description } = items[target];
	return { index: target, label, ...(description ? { description } : {}) };
}

/** Moves the highlight to `row` with up/down, checking each step, then presses Enter. */
function selectRow(ctl: ScreenControl, row: ScreenRow, press: (data: string) => void): void {
	const { tui } = ctl;
	const { cols } = screenSize(tui);
	const start = tui.getFocused?.();
	const now = (): ScreenView => describeComponent(tui.getFocused?.(), ctl.composer, cols).view;
	const { index: target, label } = row;
	const rows = now().items?.length ?? 0;
	for (let step = 0; ; step++) {
		if (tui.getFocused?.() !== start) throw new HttpError(409, "omp's screen changed while moving to the row");
		const at = now().index;
		if (at === target) break;
		if (at === undefined) throw new HttpError(409, "can't tell which row is highlighted");
		if (step > rows) throw new HttpError(409, `omp didn't move to ${JSON.stringify(label)}`);
		press(at < target ? SCREEN_KEYS.down : SCREEN_KEYS.up);
		if (now().index === at) throw new HttpError(409, `omp didn't move to ${JSON.stringify(label)}`);
	}
	if (now().items?.[target]?.label !== label) throw new HttpError(409, "the list changed while moving to the row");
	press(SCREEN_KEYS.enter);
}

const searchForm = (s: string): string => s.toLowerCase().normalize("NFKD").replace(/[^a-z0-9]+/g, " ").trim();

/** How well `label` fits `query` (both in search form), 0–1: equal, then containing it, then every word started. */
function labelScore(label: string, query: string): number {
	const l = label.replaceAll(" ", "");
	const q = query.replaceAll(" ", "");
	if (!l || !q) return 0;
	if (l === q) return 1;
	// "sonnet 4.6" never picks "Sonnet 4.5": digits must agree.
	const digits = q.replace(/\D/g, "");
	if (digits && !l.replace(/\D/g, "").includes(digits)) return 0;
	if (l.includes(q)) return 0.8 + (0.19 * q.length) / l.length;
	const words = label.split(" ");
	if (query.split(" ").every(w => words.some(x => x.startsWith(w)))) return 0.7 + (0.09 * q.length) / l.length;
	return Math.min(0.6, 1 - editDistance(l, q) / Math.max(l.length, q.length));
}

function editDistance(a: string, b: string): number {
	let prev = Array.from({ length: b.length + 1 }, (_, i) => i);
	for (let i = 1; i <= a.length; i++) {
		const row = [i];
		for (let j = 1; j <= b.length; j++) row[j] = Math.min(prev[j] + 1, row[j - 1] + 1, prev[j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1));
		prev = row;
	}
	return prev[b.length];
}

/**
 * The row `query` names: the one row of the best kind of match (equal, then containing the query, then starting
 * each of its words) on its label, or on label and description when the query names that too (e.g. "sonnet 4.6
 * openrouter"). Refused, with the reason: several rows match that well ("claude" in a model list; the shorter label
 * never wins by length), or none contains the query or starts each of its words (the close ones by spelling are
 * named, never picked).
 */
export function matchLabel(items: readonly ScreenItem[], query: string): number | string {
	const q = searchForm(query);
	const scored = items
		.map((item, i) => {
			const own = labelScore(searchForm(item.label), q);
			const full = item.description ? labelScore(searchForm(`${item.label} ${item.description}`), q) : 0;
			return { i, label: item.label, score: Math.max(own, full) };
		})
		.sort((a, b) => b.score - a.score);
	const best = scored[0];
	if (!best || best.score < 0.7) {
		const close = scored.filter(s => s.score >= 0.5).slice(0, 5);
		return close.length > 0 ? `no row matches ${JSON.stringify(query)}; close ones: ${close.map(s => s.label).join(", ")}` : `no row matches ${JSON.stringify(query)}`;
	}
	const kind = (score: number): number => (score === 1 ? 3 : score >= 0.8 ? 2 : score >= 0.7 ? 1 : 0);
	const tied = scored.filter(s => kind(s.score) === kind(best.score));
	if (tied.length === 1) return best.i;
	return `several rows match ${JSON.stringify(query)}: ${tied
		.slice(0, 5)
		.map(s => s.label)
		.join(", ")}${tied.length > 5 ? ` and ${tied.length - 5} more` : ""}`;
}

// ---- the extension ----------------------------------------------------------------------------

type ModeControl = { getState?(): unknown; set?(request: ModeRequest): Promise<ModeResult> | ModeResult };
type OmpUi = EditorUi & {
	supportsEditor?: boolean;
	getEditorText?(): string;
	setEditorText?(text: string): void;
	pasteToEditor?(text: string): void;
	getToolsExpanded?(): boolean;
	setToolsExpanded?(expanded: boolean): void;
	setTheme?(name: string): Promise<{ success?: boolean; error?: string } | undefined>;
	getAllThemes?(): Promise<Array<{ name?: string }>>;
	approve?: ApproveFn;
};
type Ctx = {
	cwd?: string;
	mode?: string;
	hasUI?: boolean;
	agent?: { kind?: string };
	isIdle?: () => boolean;
	abort?: () => void;
	hasPendingMessages?: () => boolean;
	shutdown?: () => void;
	getContextUsage?: () => { tokens?: number | null; contextWindow?: number; percent?: number | null } | undefined;
	getAsyncJobSnapshot?: () => JobSnapshot;
	compact?: (focus?: string) => Promise<unknown>;
	runEphemeralTurn?: (opts: { promptText: string; tools?: boolean; signal?: AbortSignal }) => Promise<{ replyText?: string }>;
	sessionModes?: ModeControl;
	sessionManager?: { getSessionId?: () => string; getBranch?: () => unknown[]; getUsageStatistics?: () => { cost?: number } };
	/** omp keeps this a getter for the live model. */
	model?: OmpModel;
	modelRegistry?: ModelRegistry;
	invokeTool?: (params: unknown, opts?: { signal?: AbortSignal }) => Promise<unknown>;
	resolvePlanReview?: (reviewId: string, choice: string, input?: { feedback: string }) => boolean | Promise<boolean>;
	ui?: OmpUi;
};
type ToolInfo = { name?: string; description?: unknown; parameters?: unknown; loadMode?: unknown };
type Pi = {
	on(event: string, handler: (event: unknown, ctx: Ctx) => unknown): void;
	sendUserMessage(text: string, opts?: { deliverAs?: string }): unknown;
	getSessionName?(): string | undefined;
	registerTool?(def: Record<string, unknown>): void;
	getAllTools?(): ToolInfo[];
	/** False when the model has no API key. */
	setModel?(model: OmpModel): Promise<boolean>;
	getThinkingLevel?(): string | undefined;
	setThinkingLevel?(level: string): void;
	setSessionName?(name: string): Promise<void> | void;
	getServiceTiers?(): Record<string, unknown>;
	setServiceTier?(family: string, tier: string | undefined): void;
	/** Extension, prompt and skill commands (not built-ins, not file commands). */
	getCommands?(): OmpCommand[];
};

// omp sets OMP_PROFILE for `--profile <name>`; no profile means the default one.
const PROFILE = process.env.OMP_PROFILE || process.env.PI_PROFILE || "default";
const RENAME_RETRIES = 20;
const RENAME_PAUSE_MS = 50;

const str = (v: unknown): string => (typeof v === "string" ? v : "");

/** What the bridge takes from omp's own packages; any part may be missing (an older omp). */
export type OmpModule = {
	CustomEditor?: EditorClass;
	/** Every built-in slash command (`slash-commands/builtin-registry`). */
	BUILTIN_SLASH_COMMANDS?: readonly OmpCommand[];
	/** The file slash commands for a folder (`extensibility/slash-commands`). */
	loadSlashCommands?(opts: { cwd?: string }): Promise<OmpCommand[]>;
} & Partial<FormKit>;

/** omp's modules the bridge uses, merged; one that fails to load leaves the others. omp's loader maps these imports onto the running omp. */
async function importOmp(): Promise<OmpModule> {
	const loaded = await Promise.allSettled([
		import("@oh-my-pi/pi-coding-agent"),
		import("@oh-my-pi/pi-tui/html-form/parse"),
		import("@oh-my-pi/pi-tui/html-form/data"),
		import("@oh-my-pi/pi-coding-agent/slash-commands/builtin-registry"),
		import("@oh-my-pi/pi-coding-agent/extensibility/slash-commands"),
	]);
	return Object.assign({}, ...loaded.map(m => (m.status === "fulfilled" ? m.value : {})));
}

/** `loadOmp` is for tests; omp calls this with `pi` only. */
export default function rogerrogerBridge(pi: Pi, loadOmp: () => Promise<OmpModule> = importOmp): void {
	const env = process.env.OMP_VOICE_BRIDGE;
	if (env === "off") return;
	const force = env === "force";

	const hub = new Hub();
	let ctx: Ctx | undefined;
	let server: Server | undefined;
	let handler: Handler | undefined;
	let file: string | undefined;
	let token = "";
	let port = 0;
	let started = 0;
	let written = "";
	let working = false;
	let lastActive = Date.now();
	let askWrapped = false;
	let composerWatched = false;
	let composer: (() => ComposerEditor | undefined) | undefined;
	// omp's TUI, caught by the editor factory (`watchComposer`); the screen endpoints read and operate it.
	let screenTui: ScreenTui | undefined;
	// omp's interactive mode, found once in that TUI (`findQueueHost`); the queue endpoints use its session.
	let queueHostFound: QueueHost | undefined;
	// The built-in ask is concurrency "exclusive"; an extension tool can't declare that, so calls queue here.
	let askQueue: Promise<unknown> = Promise.resolve();
	// omp's own modules, loaded once on first use (the composer editor, the ask form rules).
	let ompModules: Promise<OmpModule> | undefined;
	const omp = (): Promise<OmpModule> => (ompModules ??= loadOmp().catch(() => ({})));

	const isIdle = (): boolean => {
		try {
			if (typeof ctx?.isIdle === "function") return Boolean(ctx.isIdle());
		} catch {}
		return !working;
	};

	const info = (): SessionInfo => {
		const cwd = String(ctx?.cwd ?? process.cwd());
		let sessionId = "";
		let title: string | null = null;
		try {
			sessionId = String(ctx?.sessionManager?.getSessionId?.() ?? "");
		} catch {}
		try {
			title = pi.getSessionName?.() || null;
		} catch {}
		return { sessionId, folder: basename(cwd) || cwd, title, cwd, profile: PROFILE };
	};

	const modelState = (): ModelState => {
		const m = ctx?.model;
		return { model: m ? modelInfo(m) : null, thinking: pi.getThinkingLevel?.() || "off", levels: levelsOf(m) };
	};

	const approvals = new ApprovalGate();
	let approvalWrapped = false;

	function sessionState(): SessionState {
		const c = ctx;
		const read = <T>(fn: () => T, fallback: T): T => {
			try {
				return fn();
			} catch {
				return fallback;
			}
		};
		const context = read((): ContextUsage | null => {
			const u = c?.getContextUsage?.();
			if (typeof u?.tokens !== "number" || typeof u.contextWindow !== "number") return null;
			const percent = typeof u.percent === "number" ? u.percent : u.contextWindow > 0 ? (u.tokens / u.contextWindow) * 100 : 0;
			return { tokens: u.tokens, window: u.contextWindow, percent: Math.round(percent * 10) / 10 };
		}, null);
		const cost = read(() => {
			const v = c?.sessionManager?.getUsageStatistics?.()?.cost;
			return typeof v === "number" && Number.isFinite(v) ? v : null;
		}, null);
		const modes = read(() => (typeof c?.sessionModes?.getState === "function" ? modesOf(c.sessionModes.getState()) : null), null);
		const fast = read(() => {
			const family = tierFamily(c?.model);
			return family && typeof pi.getServiceTiers === "function" ? isFast(pi.getServiceTiers(), family) : null;
		}, null);
		const ui = c?.ui;
		const toolsExpanded = read(() => (typeof ui?.getToolsExpanded === "function" ? Boolean(ui.getToolsExpanded()) : null), null);
		return {
			name: read(() => pi.getSessionName?.() || null, null),
			context,
			cost,
			modes,
			fast,
			toolsExpanded,
			jobs: read(() => jobsOf(c?.getAsyncJobSnapshot?.()), []),
			queued: read(() => Boolean(c?.hasPendingMessages?.()), false),
		};
	}

	/** Every part is checked before any is changed; the theme goes first because only it can fail. */
	async function setSession(change: SessionChange): Promise<void> {
		const ui = ctx?.ui;
		const family = tierFamily(ctx?.model);
		if (change.name !== undefined && typeof pi.setSessionName !== "function") throw new HttpError(422, "this omp can't rename sessions from an extension");
		if (change.toolsExpanded !== undefined && typeof ui?.setToolsExpanded !== "function") throw new HttpError(422, "this session can't expand tool output (not the TUI)");
		if (change.fast !== undefined) {
			if (!family) throw new HttpError(422, "this model has no fast mode");
			if (typeof pi.setServiceTier !== "function") throw new HttpError(422, "this omp can't change the service tier from an extension");
		}
		if (change.theme !== undefined && typeof ui?.setTheme !== "function") throw new HttpError(422, "this session can't change themes (not the TUI)");
		if (change.theme !== undefined) {
			// omp falls back to its dark theme when asked for one it can't load, so an unknown name is refused first.
			const wanted = change.theme.toLowerCase();
			const known = typeof ui?.getAllThemes === "function" ? (await ui.getAllThemes()).map(t => str(t?.name)).find(n => n.toLowerCase() === wanted) : change.theme;
			if (!known) throw new HttpError(400, `omp has no theme ${change.theme}`);
			const result = await ui?.setTheme?.(known);
			if (result?.success !== true) throw new HttpError(400, result?.error || `omp has no theme ${change.theme}`);
		}
		if (change.name !== undefined) await pi.setSessionName?.(change.name);
		if (change.toolsExpanded !== undefined) ui?.setToolsExpanded?.(change.toolsExpanded);
		if (change.fast !== undefined && family) {
			const tiers = pi.getServiceTiers?.();
			if (change.fast) pi.setServiceTier?.(family, "priority");
			else if (isFast(tiers, family)) pi.setServiceTier?.(family, undefined);
		}
	}

	/** Set while `startCompaction` waits: called on omp's `session_before_compact` (the summary is about to be made). */
	let compactionBegan: (() => void) | undefined;

	/**
	 * Starts `ctx.compact`. In the TUI it resolves only when compaction ends, and a refusal ("Nothing to compact") is
	 * shown on screen rather than thrown, so the start is told by `session_before_compact`: before it, the promise
	 * settling means omp didn't compact. Without either within COMPACT_START_MS it counts as started.
	 */
	async function startCompaction(focus: string | undefined): Promise<void> {
		const c = ctx;
		if (typeof c?.compact !== "function") throw new HttpError(422, "this omp can't compact from an extension");
		if (!isIdle()) throw new HttpError(409, "omp is working; compact once it is idle");
		if (compactionBegan) throw new HttpError(409, "a compaction is starting");
		const { promise: began, resolve } = Promise.withResolvers<"started">();
		compactionBegan = () => resolve("started");
		const timer = setTimeout(() => resolve("started"), COMPACT_START_MS);
		const run = Promise.resolve(c.compact(focus));
		try {
			const first = await Promise.race([run.then(() => "ended" as const, (e: unknown) => (e instanceof Error ? e : new Error(String(e)))), began]);
			if (first instanceof Error) throw new HttpError(409, first.message);
			if (first === "ended") throw new HttpError(409, "omp didn't compact: nothing to compact yet, or a compaction is already running");
		} finally {
			clearTimeout(timer);
			compactionBegan = undefined;
			settle(run);
		}
	}

	/** `ctx.ui`'s editor-text functions, or 422. */
	function editorUi(): OmpUi & Required<Pick<OmpUi, "getEditorText" | "setEditorText" | "pasteToEditor">> {
		const ui = ctx?.ui;
		if (ctx?.hasUI !== true || typeof ui?.getEditorText !== "function" || typeof ui.setEditorText !== "function" || typeof ui.pasteToEditor !== "function") {
			throw new HttpError(422, "this session has no interactive input box");
		}
		return ui as OmpUi & Required<Pick<OmpUi, "getEditorText" | "setEditorText" | "pasteToEditor">>;
	}

	function composerState(): ComposerState {
		const ui = editorUi();
		return { text: ui.getEditorText(), images: composer?.()?.pendingImages?.length ?? 0 };
	}

	function editComposer(action: ComposerAction, text: string | undefined): string {
		const ui = editorUi();
		switch (action) {
			case "set":
				ui.setEditorText(text ?? "");
				break;
			case "clear":
				ui.setEditorText("");
				break;
			case "append":
				ui.pasteToEditor(text ?? "");
				break;
			case "send": {
				const editor = composer?.();
				if (typeof editor?.submit !== "function") throw new HttpError(422, "this session's input box can't be sent from here");
				if (ui.getEditorText().trim() === "" && (editor.pendingImages?.length ?? 0) === 0) throw new HttpError(409, "the input box is empty");
				if (editor.disableSubmit === true) throw new HttpError(409, "omp isn't taking input right now");
				editor.submit();
				break;
			}
		}
		return ui.getEditorText();
	}

	/** omp's own Enter handler, on an empty input box only: a draft is never touched. */
	function runCommand(text: string): Promise<void> {
		const editor = composer?.();
		if (typeof editor?.onSubmit !== "function") throw new HttpError(422, "this session has no interactive input box");
		if (editor.getText() !== "" || (editor.pendingImages?.length ?? 0) > 0) throw new HttpError(409, "the input box isn't empty");
		return Promise.resolve(editor.onSubmit(text)).then(
			() => undefined,
			() => undefined,
		);
	}

	async function listCommands(): Promise<CommandInfo[]> {
		const m = await omp();
		let files: OmpCommand[] = [];
		try {
			files = (await m.loadSlashCommands?.({ cwd: ctx?.cwd })) ?? [];
		} catch {}
		let registered: OmpCommand[] = [];
		try {
			registered = pi.getCommands?.() ?? [];
		} catch {}
		return commandList(m.BUILTIN_SLASH_COMMANDS ?? [], registered, files);
	}

	/** omp's interactive mode for the queue endpoints; 422 without an interactive TUI. */
	function queueHost(): QueueHost {
		if (ctx?.hasUI === true && screenTui) queueHostFound ??= findQueueHost(screenTui);
		if (ctx?.hasUI !== true || !queueHostFound) throw new HttpError(422, "this session's prompt queue can't be reached (not the interactive TUI)");
		return queueHostFound;
	}

	/** The TUI and whether the input box holds a draft; 422 without an interactive TUI. */
	function screenControl(): ScreenControl {
		const tui = screenTui;
		if (ctx?.hasUI !== true || typeof tui?.getFocused !== "function") throw new HttpError(422, "this session has no interactive TUI");
		const editor = composer?.();
		let text = "";
		try {
			text = ctx?.ui?.getEditorText?.() ?? editor?.getText() ?? "";
		} catch {}
		return {
			tui,
			composer: editor,
			draft: text !== "" || (editor?.pendingImages?.length ?? 0) > 0,
			dialog: openDialog(hub.pending()),
			settle: () => {
				const { promise, resolve } = Promise.withResolvers<void>();
				setTimeout(resolve, SCREEN_SETTLE_MS);
				return promise;
			},
		};
	}

	/** Lets voice answer omp's tool-approval dialog (`ApprovalGate`): once, and only where omp shows one. */
	function wrapApproval(c: Ctx): void {
		const ui = c?.ui;
		if (approvalWrapped || c?.hasUI !== true || typeof ui?.approve !== "function") return;
		const original = ui.approve;
		try {
			ui.approve = approvals.wrap((request, opts) => original.call(ui, request, opts));
			approvalWrapped = ui.approve !== original;
		} catch {}
	}

	const removeFile = (): void => {
		const f = file;
		file = undefined;
		written = "";
		if (!f) return;
		try {
			rmSync(f, { force: true });
			rmSync(`${f}.tmp`, { force: true });
		} catch {}
	};

	/** Writes the session file (temp file + rename) when its contents changed. */
	function publish(): void {
		if (!file) return;
		const i = info();
		const json = JSON.stringify({
			protocol: PROTOCOL,
			bridgeVersion: BRIDGE_VERSION,
			port,
			token,
			pid: process.pid,
			sessionId: i.sessionId,
			cwd: i.cwd,
			folder: i.folder,
			title: i.title,
			profile: i.profile,
			started,
		});
		if (json === written) return;
		mkdirSync(dirname(file), { recursive: true });
		const tmp = `${file}.tmp`;
		writeFileSync(tmp, json);
		written = json;
		moveIntoPlace(tmp, file, 0);
	}

	/** The app may hold the session file open for a moment; retry the rename without blocking omp. */
	function moveIntoPlace(tmp: string, dest: string, attempt: number): void {
		try {
			if (file !== dest) {
				rmSync(tmp, { force: true });
				return;
			}
			renameSync(tmp, dest);
		} catch (err) {
			const code = err instanceof Error && "code" in err ? err.code : undefined;
			if (attempt < RENAME_RETRIES && (code === "EPERM" || code === "EBUSY" || code === "EACCES")) {
				const t = setTimeout(() => moveIntoPlace(tmp, dest, attempt + 1), RENAME_PAUSE_MS);
				t.unref?.();
			} else {
				written = ""; // try again on the next event
			}
		}
	}

	function start(): void {
		if (server) return;
		token = randomBytes(32).toString("hex");
		const srv = createServer((req, res) => {
			if (handler) handler(req, res);
			else reply(res, 503, { error: "starting" });
		});
		server = srv;
		srv.on("error", () => {
			if (server === srv) stop();
		});
		try {
			srv.setTimeout?.(0); // event streams are quiet for long stretches
		} catch {}
		srv.listen(0, "127.0.0.1", () => {
			try {
				if (server !== srv) return;
				const addr = srv.address();
				if (!addr || typeof addr === "string") return stop();
				port = addr.port;
				started = Date.now();
				handler = createHandler({
					token,
					port,
					sendUserMessage: (text, opts) => {
						lastActive = Date.now();
						return opts ? pi.sendUserMessage(text, opts) : pi.sendUserMessage(text);
					},
					abort: () => ctx?.abort?.(),
					isIdle,
					lastActive: () => lastActive,
					info,
					branch: () => ctx?.sessionManager?.getBranch?.() ?? [],
					suggestion: () => predictionOf(composer?.()),
					pending: () => hub.pending(),
					answerAsk: (callId, answers) => hub.answerAsk(callId, answers),
					answerPlanReview: (reviewId, choice, feedback) => {
						const c = ctx;
						if (typeof c?.resolvePlanReview !== "function") throw new Error("this omp can't answer plan reviews");
						return c.resolvePlanReview(reviewId, choice, feedback === undefined ? undefined : { feedback });
					},
					modelState,
					models: () => (ctx?.modelRegistry?.getAvailable?.() ?? []).map(modelInfo),
					setModel: async (provider, id) => {
						const found = findModel(ctx?.modelRegistry, provider, id);
						if (typeof found === "string") return found;
						if (typeof pi.setModel !== "function") throw new Error("this omp can't change models from an extension");
						return (await pi.setModel(found)) ? "ok" : "no-key";
					},
					setThinking: level => {
						if (typeof pi.setThinkingLevel !== "function") throw new Error("this omp can't set the thinking level from an extension");
						pi.setThinkingLevel(level);
					},
					subscribe: sink => hub.subscribe(sink),
					session: sessionState,
					setSession,
					setMode: async request => {
						const modes = ctx?.sessionModes;
						return typeof modes?.set === "function" ? await modes.set(request) : undefined;
					},
					compact: startCompaction,
					btw: async (text, signal) => {
						const run = ctx?.runEphemeralTurn;
						if (typeof run !== "function") throw new HttpError(422, "side questions need a newer omp");
						const { replyText } = await run({ promptText: text, tools: false, signal });
						return typeof replyText === "string" ? replyText : "";
					},
					composer: composerState,
					editComposer,
					runCommand,
					commands: listCommands,
					quit: () => ctx?.shutdown?.(),
					answerApproval: (toolCallId, decision) => approvals.answer(toolCallId, decision, hub.pending().approvals),
					screen: () => {
						const c = screenControl();
						return readScreen(c.tui, c.composer);
					},
					operateScreen: request => operateScreen(screenControl(), request),
					queue: () => ({ items: readQueue(queueHost()) }),
					removeQueued: (index, text) => removeQueued(queueHost(), index, text),
					clearQueue: () => clearQueued(queueHost()),
				});
				// ROGERROGER_SESSIONS_DIR (when set) replaces the folder, as in crates/engine/src/paths.rs.
				const dir =
					process.env.ROGERROGER_SESSIONS_DIR ||
					join(process.env.LOCALAPPDATA || join(homedir(), "AppData", "Local"), "rogerroger", "omp-sessions");
				file = join(dir, `${process.pid}-${port}.json`);
			} catch {
				stop();
				return;
			}
			try {
				publish();
			} catch {
				// Same as a failed publish on any event: keep serving and write the file again on the next event.
				written = "";
			}
		});
		srv.unref();
		process.on("exit", removeFile);
	}

	function stop(): void {
		removeFile();
		process.off("exit", removeFile);
		hub.closeAll();
		const srv = server;
		server = undefined;
		handler = undefined;
		port = 0;
		try {
			srv?.close();
			srv?.closeAllConnections?.();
		} catch {}
	}

	/** Wraps the built-in `ask` so a voice answer can win. Once, and only if the built-in exists. */
	function wrapAsk(): void {
		if (askWrapped || typeof pi.registerTool !== "function" || typeof pi.getAllTools !== "function") return;
		const nativeAsk = pi.getAllTools().find(t => t?.name === "ask");
		if (!nativeAsk) return;
		askWrapped = true;
		pi.registerTool({
			name: "ask",
			label: "Ask",
			description: nativeAsk.description,
			parameters: nativeAsk.parameters,
			approval: "read", // an extension tool defaults to the exec tier, which would prompt
			...(nativeAsk.loadMode ? { loadMode: nativeAsk.loadMode } : {}),
			execute(toolCallId: string, params: AskParams, signal: AbortSignal | undefined, _onUpdate: unknown, c: Ctx) {
				const run = askQueue.then(async () => {
					const invokeTool = c?.invokeTool;
					if (typeof invokeTool !== "function") throw new Error("ask: this omp has no ctx.invokeTool");
					return runAsk(toolCallId, params, signal, (p, opts) => invokeTool.call(c, p, opts), hub, formKit(await omp()));
				});
				askQueue = run.then(
					() => undefined,
					() => undefined,
				);
				return run;
			},
		});
	}

	/**
	 * Starts reading the composer prediction (`watchComposer`): once, and only with an interactive UI that can swap
	 * editors. `CustomEditor` comes from omp itself; any failure leaves the editor alone and suggestions unavailable.
	 */
	function watchPrediction(c: Ctx): void {
		const ui = c?.ui;
		if (composerWatched || c?.hasUI !== true || typeof ui?.setEditorComponent !== "function" || typeof ui.getEditorComponent !== "function") return;
		composerWatched = true;
		omp().then(m => {
			try {
				if (typeof m.CustomEditor === "function") {
					composer = watchComposer(ui, m.CustomEditor, t => {
						screenTui = t as ScreenTui;
					});
				}
			} catch {}
		});
	}

	/** Every event: remember the latest ctx, run `fn`, and rewrite the session file if cwd, session or title changed. */
	const on = (event: string, fn?: (c: Ctx, e: Record<string, unknown>) => void): void => {
		pi.on(event, (e, c) => {
			try {
				if (c) ctx = c;
				fn?.(c, e && typeof e === "object" ? (e as Record<string, unknown>) : {});
				publish();
			} catch {}
		});
	};

	on("session_start", c => {
		if (force || (c?.agent?.kind === "main" && c?.mode === "tui" && c?.hasUI === true)) {
			start();
			wrapAsk();
			watchPrediction(c);
			wrapApproval(c);
		}
	});
	on("session_switch", () => hub.clearApprovals());
	on("session_before_compact", () => compactionBegan?.());
	on("input", () => {
		lastActive = Date.now();
	});
	on("turn_start", () => {
		lastActive = Date.now();
	});
	on("turn_end");
	on("agent_start", () => {
		working = true;
		hub.emit("state", { state: "working" });
	});
	on("agent_end", (_c, e) => {
		working = false;
		hub.clearApprovals();
		// omp may still be busy (queued prompts, auto-compaction, a scheduled continuation): idle only when it is.
		if (e.willContinue === true || !isIdle()) return;
		hub.emit("state", { state: "idle" });
		hub.emit("turn_end", {});
	});
	on("tool_approval_requested", (_c, e) => hub.openApproval(str(e.toolCallId), str(e.toolName)));
	on("tool_approval_resolved", (_c, e) => hub.closeApproval(str(e.toolCallId)));
	on("plan_review_requested", (_c, e) => hub.openPlan(str(e.reviewId), typeof e.title === "string" ? e.title : null));
	on("plan_review_resolved", (_c, e) => hub.closePlan(str(e.reviewId)));
	on("session_shutdown", () => stop());
}
