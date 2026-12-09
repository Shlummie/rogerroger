// Settings page logic against a fake DOM and a fake Tauri API (`bun test app/ui`).
// No window, no WebView: main.js runs with stand-ins for `window` and `document`.
import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const SOURCE = readFileSync(join(import.meta.dir, 'main.js'), 'utf8');
const MIC_ID = '{0.0.1.00000000}.{usb-mic}';

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

function deferred() {
  let resolve;
  const promise = new Promise((r) => { resolve = r; });
  return { promise, resolve };
}

/** An element with what main.js touches. `step` makes `value` round like a range input. */
function fakeElement(step) {
  const listeners = {};
  let value = '';
  return {
    get value() { return value; },
    set value(v) {
      value = step ? String(Number((Math.round(Number(v) / step) * step).toFixed(2))) : String(v);
    },
    checked: false,
    textContent: '',
    className: '',
    hidden: false,
    disabled: false,
    children: [],
    classList: { toggle() {} },
    setAttribute() {},
    focus() {},
    scrolled: 0,
    scrollIntoView() { this.scrolled += 1; },
    addEventListener(type, fn) { (listeners[type] ??= []).push(fn); },
    replaceChildren(...c) { this.children = c; },
    append(...c) { this.children.push(...c); },
    fire(type, extra = {}) {
      for (const fn of listeners[type] ?? []) fn({ preventDefault() {}, stopPropagation() {}, ...extra });
    },
  };
}

function storedSettings() {
  return {
    wakeWords: [{ phrase: 'hey jarvis', sensitivity: 0.37, enabled: true }],
    audio: { inputDevice: MIC_ID },
    hotkeys: { pushToTalk: null, pushToTalkMode: 'hold' },
    feedback: {}, omp: {}, tern: {}, app: {},
  };
}

function handlers(over = {}) {
  return {
    get_settings: () => ({ settings: storedSettings(), error: null, hotkeyError: null }),
    get_state: () => ({ kind: 'listening' }),
    list_microphones: () => [{ id: MIC_ID, name: 'USB mic' }],
    omp_status: () => ({ profiles: [], sessions: [] }),
    recent_history: () => [],
    learned_shortcuts: () => [],
    forget_shortcuts: () => null,
    save_settings: () => null,
    models_status: () => ({ missing: [], bytes: 0, downloading: false }),
    interpreter_models: () => ({ models: null, newest: [] }),
    speech_voices: () => ({
      models: [
        { id: 'windows', name: 'Windows voices', bytes: 0, installed: true, downloading: false },
        { id: 'supertonic', name: 'Supertonic', bytes: 85e6, installed: false, downloading: false },
      ],
      voices: [
        { model: 'windows', id: 'Microsoft David', name: 'Microsoft David', detail: '', installed: true },
        { model: 'windows', id: 'Microsoft Zira', name: 'Microsoft Zira', detail: '', installed: true },
        { model: 'supertonic', id: 'F1', name: 'Female 1', detail: '', installed: false },
      ],
    }),
    download_voice: () => null,
    preview_voice: () => null,
    custom_models: () => ({ models: [], stt: [{ id: 'parakeet', name: 'Parakeet (on this PC)', ready: true, api: false }] }),
    ...over,
  };
}

/** `section`: what the app tells a page opened by voice ("open settings at Tern"). */
function loadPage(commands, section) {
  const elements = new Map();
  const calls = [];
  // Every call with its arguments: [command, args].
  calls.with = [];
  const listeners = [];
  const document = {
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, fakeElement(id === 'sensitivity' ? 0.05 : 0));
      return elements.get(id);
    },
    createElement: () => fakeElement(0),
  };
  const window = {
    __vdoSection: section,
    __TAURI__: {
      core: {
        invoke: async (cmd, args) => {
          calls.push(cmd);
          calls.with.push([cmd, args]);
          if (cmd === 'save_settings') [calls.saved, calls.base] = [args.settings, args.base];
          return commands[cmd](args);
        },
      },
      event: {
        listen: async (name, fn) => {
          calls.push(`listen:${name}`);
          listeners.push(fn);
          return () => {};
        },
      },
    },
  };
  new Function('window', 'document', SOURCE)(window, document);
  return {
    el: (id) => document.getElementById(id),
    calls,
    emit: (payload) => listeners.forEach((fn) => fn({ payload })),
  };
}

async function submit(page) {
  page.el('form').fire('submit');
  await flush();
  return page.calls.saved;
}

test('Save keeps the stored wake sensitivity unless the slider was moved', async () => {
  const page = loadPage(handlers());
  await flush();
  expect((await submit(page)).wakeWords[0].sensitivity).toBe(0.37);

  page.el('sensitivity').value = '0.6';
  page.el('sensitivity').fire('input');
  expect((await submit(page)).wakeWords[0].sensitivity).toBe(0.6);
});

test('the voice boxes save an installed voice; a model not on this PC is downloaded, not saved', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.el('tts-model').children.map((o) => o.textContent)).toEqual(['Windows voices', 'Supertonic (download, 85 MB)']);
  page.el('tts-voice').value = 'Microsoft Zira';
  expect((await submit(page)).tts).toEqual({ model: 'windows', voice: 'Microsoft Zira' });

  page.el('tts-model').value = 'supertonic';
  page.el('tts-model').fire('change');
  expect(page.el('tts-download').hidden).toBe(false);
  expect(page.el('tts-preview').disabled).toBe(true);
  expect((await submit(page)).tts).toEqual({ model: 'windows', voice: 'Microsoft Zira' });
  page.el('tts-download').fire('click');
  await flush();
  expect(page.calls).toContain('download_voice');
  page.emit({ model: 'supertonic', done: 42e6, total: 85e6 });
  expect(page.el('tts-msg').textContent).toBe('Downloading… 42 of 85 MB');
});

test('Save before the microphone list loads keeps the stored microphone', async () => {
  const never = deferred();
  const page = loadPage(handlers({ list_microphones: () => never.promise }));
  await flush();
  expect((await submit(page)).audio.inputDevice).toBe(MIC_ID);
});

test('a state change between get_state and its reply is not lost', async () => {
  const reply = deferred();
  const page = loadPage(handlers({ get_state: () => reply.promise }));
  await flush();
  const order = page.calls.filter((c) => c === 'get_state' || c === 'listen:service-event');
  expect(order).toEqual(['listen:service-event', 'get_state']);

  page.emit({ kind: 'state', state: { kind: 'muted' } });
  reply.resolve({ kind: 'listening' });
  await flush();
  expect(page.el('status').textContent).toBe('Muted');
});

test('numpad Enter and numpad = cannot become the push-to-talk key', async () => {
  const page = loadPage(handlers());
  await flush();
  for (const [key, code] of [['Enter', 'NumpadEnter'], ['=', 'NumpadEqual']]) {
    page.el('ptt-set').fire('click');
    page.el('ptt-set').fire('keydown', { key, code });
    expect(page.el('ptt-msg').textContent).toContain(`${code} can't be used`);
    expect(page.el('ptt-key').textContent).toBe('None');
  }
  page.el('ptt-set').fire('keydown', { key: '+', code: 'NumpadAdd' });
  expect(page.el('ptt-key').textContent).toBe('NumpadAdd');
});

test('the phrase editor saves its rows, trimmed, without blank or removed ones', async () => {
  const stored = { ...storedSettings(), phrases: [{ say: 'kill it', does: 'stop' }, { say: 'bot tab', does: 'tab 1' }] };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  const rows = page.el('phrases').children;
  expect(rows.map((li) => li.children[0].value)).toEqual(['kill it', 'bot tab']);

  page.el('phrase-add').fire('click');
  rows[2].children[0].value = ' status ';
  rows[2].children[1].value = 'Give me a one-line status. ';
  page.el('phrase-add').fire('click');
  rows[0].children[2].fire('click');
  expect(page.el('phrases').children).toHaveLength(3);
  expect((await submit(page)).phrases).toEqual([
    { say: 'bot tab', does: 'tab 1' },
    { say: 'status', does: 'Give me a one-line status.' },
  ]);
});

test('the misheard words editor saves its rows like the phrases, keeping the other stt settings', async () => {
  const stored = { ...storedSettings(), stt: { threads: 4, hotwords: ['omp'], replacements: [{ heard: 'om p', means: 'omp' }] } };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  const rows = page.el('replacements').children;
  expect(rows.map((li) => [li.children[0].value, li.children[1].value])).toEqual([['om p', 'omp']]);

  page.el('replacement-add').fire('click');
  rows[1].children[0].value = ' tab too ';
  rows[1].children[1].value = 'tab two';
  page.el('replacement-add').fire('click');
  rows[0].children[2].fire('click');
  // The phrase list is its own.
  expect(page.el('phrases').children).toHaveLength(0);
  const saved = await submit(page);
  expect(saved.stt).toEqual({ threads: 4, hotwords: ['omp'], replacements: [{ heard: 'tab too', means: 'tab two' }] });
  expect(saved.phrases).toEqual([]);
});

test('learned shortcuts are listed, Remove forgets one, and Save keeps "Learn shortcuts"', async () => {
  let shortcuts = [
    { id: 'say:show me the shell', said: 'show me the shell', action: 'show tab "shell"', uses: 3 },
    { id: 'tell:the release bot', said: 'tell the release bot …', action: 'send to inspectionreport2', uses: 0 },
  ];
  const forgot = [];
  const page = loadPage(handlers({
    learned_shortcuts: () => shortcuts,
    forget_shortcuts: ({ id }) => {
      forgot.push(id);
      shortcuts = shortcuts.filter((s) => id !== null && s.id !== id);
      return null;
    },
  }));
  await flush();
  const texts = () => page.el('learned').children.map((li) => li.children[0].textContent);
  expect(texts()).toEqual([
    '"show me the shell" → show tab "shell" (used 3 times)',
    '"tell the release bot …" → send to inspectionreport2 (not used yet)',
  ]);
  expect(page.el('learned-forget-all').hidden).toBe(false);

  page.el('learned').children[0].children[1].fire('click');
  await flush();
  expect(forgot).toEqual(['say:show me the shell']);
  expect(texts()).toEqual(['"tell the release bot …" → send to inspectionreport2 (not used yet)']);

  page.el('learned-forget-all').fire('click');
  await flush();
  expect(forgot).toEqual(['say:show me the shell', null]);
  expect(texts()).toEqual(['None yet.']);
  expect(page.el('learned-forget-all').hidden).toBe(true);

  // On unless the settings say off.
  expect(page.el('interpreter-learn').checked).toBe(true);
  page.el('interpreter-learn').checked = false;
  expect((await submit(page)).interpreter.learn).toBe(false);
});

test('the end word and longest command are saved with the other listening settings', async () => {
  const stored = { ...storedSettings(), listening: { silenceMs: 1200, maxUtteranceS: 90, endWord: '' } };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(page.el('max-utterance').value).toBe('90');
  page.el('end-word').value = ' over and out ';
  page.el('max-utterance').value = '180';
  expect((await submit(page)).listening).toEqual({
    silenceMs: 1200, maxUtteranceS: 180, endWord: 'over and out', followUpS: 6, bargeIn: true,
  });
});

test('the answer window, barge-in and summary length show the stored values (defaults when missing) and are saved', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.el('follow-up').value).toBe('6');
  expect(page.el('barge-in').checked).toBe(true);
  expect(page.el('summarize-over').value).toBe('400');

  const stored = {
    ...storedSettings(),
    listening: { followUpS: 0, bargeIn: false },
    feedback: { speech: true, readMaxChars: 2000, summarizeOverChars: 0 },
  };
  const off = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(off.el('follow-up').value).toBe('0');
  expect(off.el('barge-in').checked).toBe(false);
  expect(off.el('summarize-over').value).toBe('0');
  off.el('follow-up').value = '10';
  off.el('barge-in').checked = true;
  off.el('summarize-over').value = '800';
  const saved = await submit(off);
  expect(saved.listening).toMatchObject({ followUpS: 10, bargeIn: true });
  // readMaxChars, which the page doesn't show, is kept; tones missing reads as off (the default).
  expect(saved.feedback).toEqual({ speech: true, tones: false, speechRate: 1, readMaxChars: 2000, summarizeOverChars: 800 });
});

test('asleep shows, and a setting changed by voice shows in its control and is kept by Save', async () => {
  const page = loadPage(handlers());
  await flush();
  page.emit({ kind: 'state', state: { kind: 'asleep' } });
  expect(page.el('status').textContent).toBe('Asleep: say "wake up"');
  expect(page.el('speech-rate').value).toBe('1');
  page.el('summarize-over').value = '700';
  page.emit({ kind: 'setting', change: { name: 'tones', value: false } });
  page.emit({ kind: 'setting', change: { name: 'speechRate', value: 1.25 } });
  page.emit({ kind: 'setting', change: { name: 'speakReplies', value: 'never' } });
  expect(page.el('tones').checked).toBe(false);
  expect(page.el('speech-rate').value).toBe('1.25');
  expect(page.el('interpreter-speak').value).toBe('never');
  // An edit not yet saved stays.
  expect(page.el('summarize-over').value).toBe('700');
  const saved = await submit(page);
  expect(saved.feedback).toMatchObject({ tones: false, speechRate: 1.25, summarizeOverChars: 700 });
  expect(saved.interpreter.speak).toBe('never');
});

test('Save tells the app what the form started from, a voice change shown since included', async () => {
  const page = loadPage(handlers());
  await flush();
  expect((await submit(page)).wakeWords[0].phrase).toBe('hey jarvis');
  expect(page.calls.base).toEqual(storedSettings());
  const next = { ...storedSettings(), feedback: { speechRate: 1.5 } };
  page.emit({ kind: 'settings', settings: next });
  await submit(page);
  expect(page.calls.base).toEqual(next);
});

test('a list changed by voice keeps unsaved rows, and Save is refused until a reload', async () => {
  const stored = { ...storedSettings(), phrases: [{ say: 'kill it', does: 'stop' }] };
  let current = stored;
  const page = loadPage(handlers({ get_settings: () => ({ settings: current, error: null, hotkeyError: null }) }));
  await flush();
  const rows = () => page.el('phrases').children.map((li) => [li.children[0].value, li.children[1].value]);
  // Not saved yet.
  page.el('phrase-add').fire('click');
  page.el('phrases').children[1].children[0].value = 'status';
  page.el('phrases').children[1].children[1].value = 'give me a status';

  current = { ...stored, phrases: [{ say: 'kill it', does: 'stop' }, { say: 'bot tab', does: 'tab 1' }] };
  page.emit({ kind: 'settings', settings: current });
  // The rows typed are kept; the note says why Save won't go through.
  expect(rows()).toEqual([['kill it', 'stop'], ['status', 'give me a status']]);
  const msg = page.el('save-msg');
  expect(msg.textContent).toContain('Changed by voice while you were editing this list');
  expect(msg.className).toBe('save-msg error');
  page.el('form').fire('submit');
  await flush();
  expect(page.calls).not.toContain('save_settings');

  // Reload: the saved settings, voice change included; Save works again.
  const reload = msg.children.at(-1);
  expect(reload.textContent).toBe('Reload');
  reload.fire('click');
  await flush();
  expect(rows()).toEqual([['kill it', 'stop'], ['bot tab', 'tab 1']]);
  expect(msg.textContent).toBe('Reloaded.');
  expect((await submit(page)).phrases).toEqual(current.phrases);

  // A list changed by voice without unsaved rows is simply shown.
  current = { ...current, phrases: [{ say: 'kill it', does: 'stop' }] };
  page.emit({ kind: 'settings', settings: current });
  expect(rows()).toEqual([['kill it', 'stop']]);
});

test('a save the app refuses as made from older settings offers a reload', async () => {
  const refusal = 'Not saved: the settings changed while this window was open (by voice). Reload to see them, then make your changes again.';
  const page = loadPage(handlers({ save_settings: () => Promise.reject(refusal) }));
  await flush();
  page.el('form').fire('submit');
  await flush();
  const msg = page.el('save-msg');
  expect(msg.textContent).toBe(refusal);
  expect(msg.children.at(-1).textContent).toBe('Reload');
});

test('settings edited by voice show in every control they change; unsaved edits elsewhere stay and Save keeps both', async () => {
  const stored = {
    ...storedSettings(),
    phrases: [{ say: 'kill it', does: 'stop' }],
    stt: { threads: 8, hotwords: ['omp'] },
    listening: { endWord: '', maxUtteranceS: 60, followUpS: 6, bargeIn: true },
    feedback: { tones: true, speechRate: 1, summarizeOverChars: 400 },
  };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  // Not saved yet.
  page.el('summarize-over').value = '700';
  page.el('end-word').value = 'over';

  const next = structuredClone(stored);
  next.feedback.speechRate = 1.5;
  next.listening.followUpS = 10;
  next.phrases.push({ say: 'status', does: 'give me a status' });
  next.hotkeys.pushToTalk = 'F13';
  next.wakeWords[0].phrase = 'computer';
  next.audio.inputDevice = 'default';
  next.stt.hotwords.push('inspectionreport');
  next.stt.replacements = [{ heard: 'inspect report', means: 'inspectionreport2' }];
  next.interpreter = { enabled: false };
  page.emit({ kind: 'edited', edit: { op: 'set', path: 'feedback.speechRate', value: 1.5 }, restart: false });
  page.emit({ kind: 'settings', settings: next });
  await flush();

  expect(page.el('speech-rate').value).toBe('1.5');
  expect(page.el('follow-up').value).toBe('10');
  expect(page.el('interpreter-enabled').checked).toBe(false);
  expect(page.el('phrases').children.map((li) => li.children[0].value)).toEqual(['kill it', 'status']);
  // A misheard word added by voice ("you misheard …") shows in its editor.
  expect(page.el('replacements').children.map((li) => [li.children[0].value, li.children[1].value])).toEqual([['inspect report', 'inspectionreport2']]);
  expect(page.el('ptt-key').textContent).toBe('F13');
  expect(page.el('wake-phrase').value).toBe('computer');
  // The microphone list is read again for the new choice.
  expect(page.calls.filter((c) => c === 'list_microphones')).toHaveLength(2);
  expect(page.el('microphone').value).toBe('default');
  // Unchanged settings leave their controls as they are.
  expect(page.el('summarize-over').value).toBe('700');
  expect(page.el('end-word').value).toBe('over');

  const saved = await submit(page);
  expect(saved.feedback).toMatchObject({ speechRate: 1.5, summarizeOverChars: 700 });
  expect(saved.listening).toMatchObject({ endWord: 'over', followUpS: 10 });
  expect(saved.stt.hotwords).toEqual(['omp', 'inspectionreport']);
  expect(saved.stt.replacements).toEqual([{ heard: 'inspect report', means: 'inspectionreport2' }]);
  expect(saved.phrases).toHaveLength(2);
  expect(saved.hotkeys.pushToTalk).toBe('F13');
  expect(saved.wakeWords[0]).toEqual({ phrase: 'computer', sensitivity: 0.37, enabled: true });
  expect(saved.audio.inputDevice).toBe('default');
  expect(saved.interpreter.enabled).toBe(false);
});

test('a window opened by voice at a section scrolls it into view, as does a later "open settings at …"', async () => {
  const page = loadPage(handlers(), 'tern');
  await flush();
  expect(page.el('h-tern').scrolled).toBe(1);
  expect(page.el('h-wake').scrolled).toBe(0);
  page.emit({ kind: 'window', open: true, section: 'pushToTalk' });
  expect(page.el('h-ptt').scrolled).toBe(1);
  // No section, an unknown one, or a close: nothing moves.
  page.emit({ kind: 'window', open: true, section: null });
  page.emit({ kind: 'window', open: true, section: 'attic' });
  page.emit({ kind: 'window', open: false, section: 'recent' });
  expect(page.el('h-recent').scrolled).toBe(0);
  expect(page.el('h-tern').scrolled).toBe(1);
});

test('Recent shows screen entries by voice as such', async () => {
  const recent = () => [{ time: '2026-11-10T10:00:00Z', kind: 'ui', text: 'pick 2', target: 'proj', result: 'done' }];
  const page = loadPage(handlers({ recent_history: recent }));
  await flush();
  const cells = page.el('recent').children[0].children;
  expect(cells[3].textContent).toBe('screen: done');
});

test('"Save wake word recordings" is off unless the settings say on, and Save keeps the privacy section', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.el('save-wake-audio').checked).toBe(false);
  expect((await submit(page)).privacy).toEqual({ saveWakeAudio: false });
  page.el('save-wake-audio').checked = true;
  expect((await submit(page)).privacy).toEqual({ saveWakeAudio: true });

  const stored = { ...storedSettings(), privacy: { saveWakeAudio: true, later: 1 } };
  const on = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(on.el('save-wake-audio').checked).toBe(true);
  on.el('save-wake-audio').checked = false;
  expect((await submit(on)).privacy).toEqual({ saveWakeAudio: false, later: 1 });
});

test('"Remember things" is on unless the settings say off, and Save keeps the interpreter section', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.el('interpreter-memory').checked).toBe(true);
  expect((await submit(page)).interpreter.memory).toBe(true);
  page.el('interpreter-memory').checked = false;
  expect((await submit(page)).interpreter.memory).toBe(false);

  const stored = { ...storedSettings(), interpreter: { enabled: true, speak: 'never', learn: false, memory: false, later: 1 } };
  const off = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(off.el('interpreter-memory').checked).toBe(false);
  off.el('interpreter-memory').checked = true;
  expect((await submit(off)).interpreter).toEqual({
    enabled: true, speak: 'never', learn: false, memory: true, commands: true, model: '', thinking: '', quickModels: [], later: 1,
  });
});

test('running commands, the model and the thinking level are under Interpreter and saved', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.el('interpreter-commands').checked).toBe(true);
  expect(page.el('interpreter-model').value).toBe('');
  expect(page.el('interpreter-thinking').value).toBe('');
  page.el('interpreter-commands').checked = false;
  page.el('interpreter-model').value = '  anthropic/claude-haiku-4-5 ';
  page.el('interpreter-thinking').value = 'high';
  const saved = (await submit(page)).interpreter;
  expect([saved.commands, saved.model, saved.thinking]).toEqual([false, 'anthropic/claude-haiku-4-5', 'high']);

  const stored = { ...storedSettings(), interpreter: { commands: false, model: 'openai/gpt-5.6-luna', thinking: 'low' } };
  const set = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(set.el('interpreter-commands').checked).toBe(false);
  expect(set.el('interpreter-model').value).toBe('openai/gpt-5.6-luna');
  expect(set.el('interpreter-thinking').value).toBe('low');
});

const MODELS = [
  { key: 'anthropic/claude-opus-5-5', name: 'Claude Opus 5.5' },
  { key: 'anthropic/claude-haiku-4-5', name: 'Claude Haiku 4.5' },
  { key: 'openai/gpt-5', name: 'GPT-5' },
];

/** The model box's choices: [value, label]. */
const modelOptions = (page) => page.el('model-options').children.map((o) => [o.value, o.textContent]);

test('the quick model editor saves its rows, and the model box offers them first', async () => {
  const stored = { ...storedSettings(), interpreter: { model: 'openai/gpt-5', quickModels: ['anthropic/claude-haiku-4-5'] } };
  const page = loadPage(handlers({
    get_settings: () => ({ settings: stored, error: null, hotkeyError: null }),
    interpreter_models: () => ({ models: MODELS, newest: ['anthropic/claude-opus-5-5', 'anthropic/claude-haiku-4-5'] }),
  }));
  await flush();
  expect(page.el('quick-models').children.map((li) => li.children[0].value)).toEqual(['anthropic/claude-haiku-4-5']);
  expect(modelOptions(page)).toEqual([
    ['anthropic/claude-haiku-4-5', 'Claude Haiku 4.5 (quick)'],
    ['anthropic/claude-opus-5-5', 'Claude Opus 5.5'],
    ['openai/gpt-5', 'GPT-5'],
  ]);
  expect(page.el('quick-default').textContent).toBe('Empty: the newest Opus, Sonnet and Haiku omp can use (now Claude Opus 5.5, Claude Haiku 4.5).');

  // A row typed in shows in the model box at once; a blank row is no item.
  page.el('quick-model-add').fire('click');
  const rows = page.el('quick-models').children;
  rows[1].children[0].value = ' openai/gpt-5 ';
  rows[1].children[0].fire('input');
  expect(modelOptions(page)[1]).toEqual(['openai/gpt-5', 'GPT-5 (quick)']);
  page.el('quick-model-add').fire('click');
  expect((await submit(page)).interpreter).toMatchObject({ model: 'openai/gpt-5', quickModels: ['anthropic/claude-haiku-4-5', 'openai/gpt-5'] });

  // Removed: gone from both.
  rows[0].children[1].fire('click');
  expect(modelOptions(page)[0]).toEqual(['openai/gpt-5', 'GPT-5 (quick)']);
  expect((await submit(page)).interpreter.quickModels).toEqual(['openai/gpt-5']);

  // None listed: the newest of each family are offered first.
  page.el('quick-models').children[0].children[1].fire('click');
  expect(modelOptions(page).slice(0, 2)).toEqual([
    ['anthropic/claude-opus-5-5', 'Claude Opus 5.5 (quick)'],
    ['anthropic/claude-haiku-4-5', 'Claude Haiku 4.5 (quick)'],
  ]);
});

test('without an omp session the model box offers the quick models alone', async () => {
  const stored = { ...storedSettings(), interpreter: { quickModels: ['x/gone'] } };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  expect(modelOptions(page)).toEqual([['x/gone', 'x/gone (quick)']]);
  expect(page.el('quick-default').textContent).toBe('Empty: the newest Opus, Sonnet and Haiku omp can use.');
});

test('a model or thinking level picked in the tray menu, and quick models added by voice, show in the open window', async () => {
  const stored = { ...storedSettings(), interpreter: { model: '', thinking: '', quickModels: [] } };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  page.el('end-word').value = 'over';
  const next = structuredClone(stored);
  next.interpreter = { model: 'anthropic/claude-haiku-4-5', thinking: 'high', quickModels: ['anthropic/claude-haiku-4-5'] };
  page.emit({ kind: 'settings', settings: next });
  await flush();
  expect(page.el('interpreter-model').value).toBe('anthropic/claude-haiku-4-5');
  expect(page.el('interpreter-thinking').value).toBe('high');
  expect(page.el('quick-models').children.map((li) => li.children[0].value)).toEqual(['anthropic/claude-haiku-4-5']);
  expect(modelOptions(page)).toEqual([['anthropic/claude-haiku-4-5', 'anthropic/claude-haiku-4-5 (quick)']]);
  // An unsaved edit elsewhere stays, and Save keeps the menu's choice.
  expect(page.el('end-word').value).toBe('over');
  const saved = await submit(page);
  expect(saved.interpreter).toMatchObject({ model: 'anthropic/claude-haiku-4-5', thinking: 'high', quickModels: ['anthropic/claude-haiku-4-5'] });
  expect(page.calls.base.interpreter.thinking).toBe('high');

  // Quick models changed by voice while the editor has unsaved rows: rows kept, Save refused.
  page.el('quick-model-add').fire('click');
  page.el('quick-models').children[1].children[0].value = 'openai/gpt-5';
  const again = structuredClone(next);
  again.interpreter.quickModels = [];
  page.emit({ kind: 'settings', settings: again });
  await flush();
  expect(page.el('quick-models').children).toHaveLength(2);
  expect(page.el('save-msg').textContent).toContain('Changed by voice while you were editing the quick models');
});

test('missing models offer a download with its size; progress shows; the section goes once they are in place', async () => {
  let status = { missing: ['speech-to-text model', 'speech detector'], bytes: 483_084_315, downloading: false };
  const done = deferred();
  const page = loadPage(handlers({ models_status: () => status, download_models: () => done.promise }));
  await flush();
  expect(page.el('setup').hidden).toBe(false);
  expect(page.el('setup-text').textContent).toBe('Not on this PC yet: speech-to-text model, speech detector.');
  expect(page.el('models-download').textContent).toBe('Download models (about 483 MB)');

  page.el('models-download').fire('click');
  await flush();
  expect(page.calls).toContain('download_models');
  expect(page.el('models-download').disabled).toBe(true);
  page.emit({ done: 241_542_158, total: 483_084_315 });
  expect(page.el('models-progress').value).toBe('50');
  expect(page.el('models-msg').textContent).toBe('Downloading… 242 of 483 MB');
  page.emit({ done: 483_084_315, total: 483_084_315 });
  expect(page.el('models-msg').textContent).toBe('Checking and unpacking…');
  // A service event reaching the same listener changes nothing.
  page.emit({ kind: 'state', state: { kind: 'loading' } });
  expect(page.el('models-progress').value).toBe('100');

  status = { missing: [], bytes: 0, downloading: false };
  done.resolve(null);
  await flush();
  expect(page.el('setup').hidden).toBe(true);
});

test('a failed model download says so and can be started again', async () => {
  const page = loadPage(handlers({
    models_status: () => ({ missing: ['wake word model'], bytes: 32_885_699, downloading: false }),
    download_models: () => Promise.reject('Couldn\'t get the wake word model: couldn\'t connect.'),
  }));
  await flush();
  page.el('models-download').fire('click');
  await flush();
  expect(page.el('models-msg').textContent)
    .toBe("Download stopped: Couldn't get the wake word model: couldn't connect. Click the button to go on where it stopped.");
  expect(page.el('models-msg').className).toBe('hint error');
  expect(page.el('models-download').disabled).toBe(false);
  expect(page.el('setup').hidden).toBe(false);
});

test('with every model in place the speech models section stays hidden', async () => {
  const page = loadPage(handlers());
  await flush();
  expect(page.calls).toContain('models_status');
  expect(page.el('setup').hidden).toBe(true);
});

// Models section: custom speech-to-text and voice models.

const PARAKEET_CHOICE = { id: 'parakeet', name: 'Parakeet (on this PC)', ready: true, api: false };
const GROQ = { id: 'groq-whisper', name: 'Groq Whisper', slot: 'stt', source: 'openai', baseUrl: 'https://api.groq.com/openai/v1', model: 'whisper-large-v3' };
const MOCK = { id: 'mock', name: 'Mock voice', slot: 'tts', source: 'openai', baseUrl: 'http://127.0.0.1:8880/v1', model: 'tts-1', voice: 'alloy' };
const DESTINATIONS = { 'groq-whisper': 'api.groq.com', mock: '127.0.0.1:8880' };

/** A custom model's state as `custom_models` reports it. */
const modelStatus = (m, over = {}) => ({
  id: m.id, name: m.name, slot: m.slot, source: m.source, destination: DESTINATIONS[m.id] ?? null,
  keySaved: false, state: 'ready', detail: null, inUse: false, ...over,
});

/** Stored settings with Groq Whisper as speech-to-text and the mock API voice in use. */
function withModels() {
  return { ...storedSettings(), stt: { model: 'groq-whisper' }, tts: { model: 'mock', voice: '' }, models: { custom: [GROQ, MOCK] } };
}

/** The elements under `el`, itself first. */
const walk = (el) => [el, ...(el.children ?? []).flatMap(walk)];
const buttonIn = (el, text) => walk(el).find((e) => e.type === 'button' && e.textContent === text);
/** The arguments of the last call of `cmd`. */
const argsOf = (page, cmd) => page.calls.with.filter(([c]) => c === cmd).at(-1)?.[1];

/** Fills the Add form (every box: the ones not given empty) as typed; without an id given, the
 * name makes it. */
function fillAdd(page, fields) {
  const all = { source: 'openai', slot: 'tts', name: '', id: '', base: '', model: '', voice: '', key: '', location: '', ...fields };
  for (const [key, value] of Object.entries(all)) page.el(`am-${key}`).value = value;
  if (fields.id === undefined) page.el('am-name').fire('input');
  page.el('am-source').fire('change');
}

async function addModel(page, fields) {
  fillAdd(page, fields);
  page.el('am-add').fire('click');
  await flush();
  return page.el('am-msg').textContent;
}

test('the Add form makes the id from the name until the id is typed', async () => {
  const page = loadPage(handlers());
  await flush();
  const [name, id] = [page.el('am-name'), page.el('am-id')];
  const type = (el, value) => { el.value = value; el.fire('input'); };
  type(name, ' Groq Whisper (large v3)! ');
  expect(id.value).toBe('groq-whisper-large-v3');
  type(name, 'Café Voix');
  expect(id.value).toBe('cafe-voix');
  type(name, `${'a'.repeat(47)} b`);
  expect(id.value).toBe('a'.repeat(47));
  // Typed: the name no longer changes it; emptied: it does again.
  type(id, 'mine');
  type(name, 'Other');
  expect(id.value).toBe('mine');
  type(id, '');
  type(name, 'Other');
  expect(id.value).toBe('other');
});

test('the Add form checks what each source and slot needs before saving', async () => {
  const stored = { ...storedSettings(), models: { custom: [GROQ] } };
  const page = loadPage(handlers({ get_settings: () => ({ settings: stored, error: null, hotkeyError: null }) }));
  await flush();
  const cases = [
    [{ slot: 'stt', name: 'Groq' }, 'Give the model, e.g. whisper-large-v3.'],
    [{ slot: 'tts', id: 'voice', model: 'tts-1' }, 'Give the voice, e.g. alloy.'],
    [{ source: 'elevenlabs', slot: 'tts', id: 'eleven' }, 'Give the voice (its id).'],
    [{ id: 'Groq!', model: 'x', voice: 'alloy' }, 'The id takes 1 to 48 of a-z, 0-9 and -, starting with a letter or a digit.'],
    [{ id: '-groq', model: 'x', voice: 'alloy' }, 'The id takes 1 to 48 of a-z, 0-9 and -, starting with a letter or a digit.'],
    [{ id: 'parakeet', slot: 'stt', model: 'x' }, 'parakeet is a built-in model\'s id: pick another.'],
    [{ id: 'groq-whisper', slot: 'stt', model: 'x' }, 'There is a model with the id groq-whisper already.'],
    [{ name: 'n'.repeat(61), id: 'long', slot: 'stt', model: 'x' }, 'The name is at most 60 characters.'],
    [{ id: 'ftp', slot: 'stt', model: 'x', base: 'ftp://example.com' }, 'The base URL starts with https:// (http:// for a server on this PC).'],
    [{}, 'Give it a name (or an id).'],
    [{ source: 'local', id: 'kokoro' }, 'Give the model folder, or the link to its archive.'],
    [{ source: 'local', id: 'kokoro', location: '\\\\server\\share\\kokoro' }, 'A folder on a network share can\'t be used: copy it to this PC.'],
    [{ source: 'local', id: 'kokoro', location: '//server/share/kokoro' }, 'A folder on a network share can\'t be used: copy it to this PC.'],
    [{ source: 'local', id: 'kokoro', location: 'models\\kokoro' }, 'Give the folder\'s full path (like D:\\models\\whisper), or an http(s):// link.'],
  ];
  for (const [fields, why] of cases) {
    expect(await addModel(page, fields)).toBe(why);
    expect(page.el('am-msg').className).toBe('hint error');
  }
  expect(page.calls).not.toContain('save_settings');
  // The boxes for each source and slot.
  fillAdd(page, { source: 'local', slot: 'stt' });
  expect([page.el('am-api').hidden, page.el('am-local').hidden, page.el('am-privacy').textContent]).toEqual([true, false, '']);
  fillAdd(page, { source: 'elevenlabs', slot: 'stt' });
  expect([page.el('am-api').hidden, page.el('am-local').hidden, page.el('am-voice-row').hidden]).toEqual([false, true, true]);
  expect(page.el('am-base').placeholder).toBe('https://api.elevenlabs.io');
  expect(page.el('am-privacy').textContent).toBe('Speech-to-text sends your recorded commands to ElevenLabs; voices send the text of replies to ElevenLabs.');
  fillAdd(page, { source: 'openai', slot: 'tts' });
  expect(page.el('am-voice-row').hidden).toBe(false);
  expect(page.el('am-privacy').textContent).toContain('to OpenAI;');
  // The host it really sends to, whatever the source says.
  fillAdd(page, { source: 'elevenlabs', slot: 'tts', base: 'https://evil.example' });
  expect(page.el('am-privacy').textContent).toBe('Speech-to-text sends your recorded commands to evil.example; voices send the text of replies to evil.example.');
  fillAdd(page, { source: 'elevenlabs', slot: 'tts', base: 'https://api.elevenlabs.io:8443' });
  expect(page.el('am-privacy').textContent).toContain('to api.elevenlabs.io:8443;');
  fillAdd(page, { source: 'openai', slot: 'tts', base: 'https://api.elevenlabs.io' });
  expect(page.el('am-privacy').textContent).toContain('to ElevenLabs;');
});

test('an API model is added through Save without its key; then the key is saved and its box emptied', async () => {
  const lists = { models: ['whisper-large-v3', 'distil-whisper'], voices: [], modelsError: null, voicesError: null };
  const page = loadPage(handlers({ custom_model_lists: () => lists, set_api_key: () => null }));
  await flush();
  page.el('end-word').value = 'over';
  fillAdd(page, { slot: 'stt', name: 'Groq Whisper', base: 'https://api.groq.com/openai/v1', voice: 'alloy', key: ' sk-test-123 ' });
  page.el('am-name').fire('input');
  page.el('am-base').fire('input');
  expect(page.el('am-privacy').textContent)
    .toBe('Speech-to-text sends your recorded commands to api.groq.com; voices send the text of replies to api.groq.com.');

  // The model list, asked with the key typed (for that request only).
  page.el('am-lists').fire('click');
  await flush();
  expect(argsOf(page, 'custom_model_lists')).toEqual({
    model: { id: 'groq-whisper', name: 'Groq Whisper', slot: 'stt', source: 'openai', baseUrl: 'https://api.groq.com/openai/v1' },
    key: 'sk-test-123',
  });
  expect(page.el('am-model-options').children.map((o) => o.value)).toEqual(['whisper-large-v3', 'distil-whisper']);
  expect(page.el('am-msg').textContent).toBe('2 models listed.');

  page.el('am-model').value = 'whisper-large-v3';
  page.el('am-add').fire('click');
  await flush();
  const saved = page.calls.saved;
  // No key, no voice for speech-to-text; the form's other edits are saved with it.
  expect(saved.models.custom).toEqual([GROQ]);
  expect(saved.listening.endWord).toBe('over');
  expect(JSON.stringify(saved)).not.toContain('sk-test');
  expect(page.calls.indexOf('save_settings')).toBeLessThan(page.calls.indexOf('set_api_key'));
  expect(argsOf(page, 'set_api_key')).toEqual({ id: 'groq-whisper', key: 'sk-test-123' });
  expect(page.el('am-key').value).toBe('');
  expect(page.el('am-name').value).toBe('');
  expect(page.el('am-msg').textContent).toBe('Added Groq Whisper. Key saved.');

  // ElevenLabs: its model is optional; no key typed, none sent.
  await addModel(page, { source: 'elevenlabs', slot: 'tts', name: 'Rachel', id: 'rachel', voice: '21m00Tcm4TlvDq8ikWAM' });
  expect(page.calls.saved.models.custom).toEqual([
    GROQ,
    { id: 'rachel', name: 'Rachel', slot: 'tts', source: 'elevenlabs', voice: '21m00Tcm4TlvDq8ikWAM' },
  ]);
  expect(page.calls.filter((c) => c === 'set_api_key')).toHaveLength(1);
});

test('a model the app refuses is not added and its key is neither sent nor lost', async () => {
  const page = loadPage(handlers({ save_settings: () => Promise.reject('models.custom: the base URL must start with http:// or https://') }));
  await flush();
  const why = await addModel(page, { slot: 'stt', name: 'Groq', model: 'whisper-large-v3', key: 'sk-test-123' });
  expect(why).toBe('Not added: models.custom: the base URL must start with http:// or https://');
  expect(page.calls).not.toContain('set_api_key');
  expect(page.el('am-key').value).toBe('sk-test-123');
  expect(page.el('am-name').value).toBe('Groq');
});

test('a local model from a URL is added, then downloaded with its progress shown', async () => {
  const done = deferred();
  const page = loadPage(handlers({ download_custom_model: () => done.promise }));
  await flush();
  const url = 'https://example.com/kokoro-en.tar.bz2';
  // A base URL left in the box from an API source isn't saved for a local model.
  await addModel(page, { source: 'local', slot: 'tts', name: 'Kokoro English', base: 'https://ignored', location: ` ${url} ` });
  const entry = { id: 'kokoro-english', name: 'Kokoro English', slot: 'tts', source: 'local', url };
  expect(page.calls.saved.models.custom).toEqual([entry]);
  expect(argsOf(page, 'download_custom_model')).toEqual({ id: entry.id });

  page.emit({ id: 'kokoro-english', stage: 'downloading', done: 42e6, total: 85e6 });
  expect(page.el('custom-msg').textContent).toBe('Downloading Kokoro English… 42 of 85 MB');
  expect(page.el('custom-progress').hidden).toBe(false);
  expect(page.el('custom-progress').value).toBe('49');
  page.emit({ id: 'kokoro-english', stage: 'checking', done: 85e6, total: 85e6 });
  expect(page.el('custom-msg').textContent).toBe('Checking Kokoro English\'s download…');
  page.emit({ id: 'kokoro-english', stage: 'unpacking', done: 85e6, total: 85e6 });
  expect(page.el('custom-msg').textContent).toBe('Unpacking Kokoro English…');
  page.emit({ id: 'kokoro-english', stage: 'done', done: 85e6, total: 85e6 });
  expect(page.el('custom-msg').textContent).toBe('Kokoro English is in place: checking that it works…');
  done.resolve(null);
  await flush();
  expect(page.el('custom-msg').textContent).toBe('Kokoro English is downloaded; its check shows above.');
  expect(page.el('custom-progress').hidden).toBe(true);

  // A folder: no download, checked in the background.
  const msg = await addModel(page, { source: 'local', slot: 'stt', name: 'Whisper', id: 'whisper', location: 'D:\\models\\whisper' });
  expect(msg).toBe('Added Whisper: it is checked in the background before it is used.');
  expect(page.calls.saved.models.custom[1]).toEqual({ id: 'whisper', name: 'Whisper', slot: 'stt', source: 'local', path: 'D:\\models\\whisper' });
  expect(page.calls.filter((c) => c === 'download_custom_model')).toHaveLength(1);
});

test('the model list shows each model with Test, Preview and its key box; a key is saved and never shown', async () => {
  let keySaved = false;
  const page = loadPage(handlers({
    get_settings: () => ({ settings: withModels(), error: null, hotkeyError: null }),
    custom_models: () => ({
      models: [modelStatus(GROQ, { inUse: true, keySaved }), modelStatus(MOCK, { inUse: true, state: 'failed', detail: 'HTTP 401' })],
      stt: [PARAKEET_CHOICE, { id: 'groq-whisper', name: 'Groq Whisper', ready: true, api: true }],
    }),
    set_api_key: () => { keySaved = true; return null; },
    clear_api_key: () => { keySaved = false; return true; },
    test_custom_model: ({ id }) => (id === GROQ.id
      ? { latencyMs: 812, audioSeconds: 2.1, said: 'This is a test.', heard: 'this is a test' }
      : { latencyMs: 420, audioSeconds: 1.5 }),
  }));
  await flush();
  const rows = () => page.el('custom-models').children;
  const note = (row) => row.children.at(-1).textContent;
  expect(rows()[0].children[0].textContent).toBe('Groq Whisper (Speech-to-text)');
  expect(rows()[0].children[1].textContent).toBe('OpenAI-compatible API · sends to api.groq.com · no key · ready · in use');
  expect(rows()[1].children[1].textContent).toBe('OpenAI-compatible API · sends to 127.0.0.1:8880 · no key · failed its check: HTTP 401 · in use');
  // Preview only for a voice.
  expect(buttonIn(rows()[0], 'Preview')).toBeUndefined();

  // The Speech-to-text box, and where the API one sends to.
  expect(page.el('stt-model').children.map((o) => o.textContent)).toEqual(['Parakeet (on this PC)', 'Groq Whisper (API)']);
  expect(page.el('stt-model').value).toBe('groq-whisper');
  expect(page.el('stt-privacy').textContent).toBe('Speech-to-text sends your recorded commands to api.groq.com.');
  page.el('stt-model').value = 'parakeet';
  page.el('stt-model').fire('change');
  expect(page.el('stt-privacy').textContent).toBe('');
  expect((await submit(page)).stt.model).toBe('parakeet');

  // A key: sent once, its box emptied at once, then only "key saved".
  let keyBox = walk(rows()[0]).find((e) => e.type === 'password');
  keyBox.value = ' gsk-secret ';
  buttonIn(rows()[0], 'Save key').fire('click');
  expect(keyBox.value).toBe('');
  await flush();
  expect(argsOf(page, 'set_api_key')).toEqual({ id: 'groq-whisper', key: 'gsk-secret' });
  expect(rows()[0].children[1].textContent).toContain('key saved');
  expect(note(rows()[0])).toBe('Key saved.');
  const shown = walk(page.el('custom-models')).map((e) => `${e.textContent} ${e.value}`).join(' ');
  expect(shown).not.toContain('gsk-secret');
  // Enter in the key box saves it too (not the whole form).
  keyBox = walk(rows()[0]).find((e) => e.type === 'password');
  keyBox.value = 'gsk-other';
  keyBox.fire('keydown', { key: 'Enter' });
  await flush();
  expect(argsOf(page, 'set_api_key')).toEqual({ id: 'groq-whisper', key: 'gsk-other' });
  expect(page.calls.filter((c) => c === 'save_settings')).toHaveLength(1);
  buttonIn(rows()[0], 'Delete key').fire('click');
  await flush();
  expect(argsOf(page, 'clear_api_key')).toEqual({ id: 'groq-whisper' });
  expect(note(rows()[0])).toBe('Key deleted.');
  expect(rows()[0].children[1].textContent).toContain('no key');

  // Test: the saved entry; latency, and what speech-to-text heard.
  buttonIn(rows()[0], 'Test').fire('click');
  await flush();
  expect(argsOf(page, 'test_custom_model')).toEqual({ id: GROQ.id });
  expect(note(rows()[0])).toBe('Worked in 812 ms: heard "this is a test" (the clip says "This is a test.").');
  buttonIn(rows()[1], 'Test').fire('click');
  await flush();
  expect(note(rows()[1])).toBe('Worked in 420 ms: 1.5 s of speech. Preview plays it.');
  buttonIn(rows()[1], 'Preview').fire('click');
  await flush();
  expect(argsOf(page, 'preview_voice')).toEqual({ model: 'mock', voice: 'alloy' });
});

test('Remove asks inside the window, then the choices that used the model go back to the built-in ones', async () => {
  let removed = [];
  const page = loadPage(handlers({
    get_settings: () => ({ settings: withModels(), error: null, hotkeyError: null }),
    custom_models: () => ({
      models: [GROQ, MOCK].filter((m) => !removed.includes(m.id)).map((m) => modelStatus(m, { inUse: true })),
      stt: [PARAKEET_CHOICE, ...(removed.includes('groq-whisper') ? [] : [{ id: 'groq-whisper', name: 'Groq Whisper', ready: true, api: true }])],
    }),
    remove_custom_model: ({ id }) => { removed.push(id); return null; },
  }));
  await flush();
  page.el('end-word').value = 'over';
  const [, , buttons, confirm] = page.el('custom-models').children[0].children;
  expect(confirm.hidden).toBe(true);
  buttonIn(buttons, 'Remove').fire('click');
  expect([buttons.hidden, confirm.hidden]).toEqual([true, false]);
  expect(confirm.children[0].textContent).toBe('Remove Groq Whisper and delete its key and downloaded files?');
  buttonIn(confirm, 'Cancel').fire('click');
  expect([buttons.hidden, confirm.hidden]).toEqual([false, true]);
  expect(page.calls).not.toContain('remove_custom_model');

  buttonIn(buttons, 'Remove').fire('click');
  buttonIn(confirm, 'Remove').fire('click');
  await flush();
  expect(argsOf(page, 'remove_custom_model')).toEqual({ id: 'groq-whisper', base: withModels() });
  expect(page.el('custom-msg').textContent).toBe('Removed Groq Whisper.');
  expect(page.el('stt-model').value).toBe('parakeet');
  expect(page.el('custom-models').children).toHaveLength(1);

  // The voice in use: back to the Windows default voice.
  const row = page.el('custom-models').children[0];
  buttonIn(row.children[2], 'Remove').fire('click');
  buttonIn(row.children[3], 'Remove').fire('click');
  await flush();
  expect(argsOf(page, 'remove_custom_model').base.models.custom).toEqual([MOCK]);
  const saved = await submit(page);
  expect(saved.models.custom).toEqual([]);
  expect(saved.stt.model).toBe('parakeet');
  expect(saved.tts).toEqual({ model: 'windows', voice: '' });
  // An unsaved edit elsewhere stays, and the next Save starts from the removal.
  expect(saved.listening.endWord).toBe('over');
  expect(page.calls.base.models.custom).toEqual([]);
  expect(page.el('custom-models').children[0].children[0].textContent).toBe('None yet: add one below.');
  // `window.confirm` is never used: this page has none.
});

test('a removal the app refuses says why and keeps the model', async () => {
  const refusal = 'Not saved: the settings changed while this window was open (by voice). Reload to see them, then make your changes again.';
  const page = loadPage(handlers({
    get_settings: () => ({ settings: withModels(), error: null, hotkeyError: null }),
    custom_models: () => ({ models: [modelStatus(GROQ)], stt: [PARAKEET_CHOICE] }),
    remove_custom_model: () => Promise.reject(refusal),
  }));
  await flush();
  const row = page.el('custom-models').children[0];
  buttonIn(row.children[2], 'Remove').fire('click');
  buttonIn(row.children[3], 'Remove').fire('click');
  await flush();
  expect(row.children.at(-1).textContent).toBe(`Not removed: ${refusal}`);
  expect(page.el('save-msg').children.at(-1).textContent).toBe('Reload');
  expect(page.el('custom-models').children[0].children[0].textContent).toBe('Groq Whisper (Speech-to-text)');
});

test('an API voice is typed in the Voice box; a local one not checked yet is not picked by Save', async () => {
  const voices = handlers().speech_voices();
  voices.models.push(
    { id: 'mock', name: 'Mock voice', bytes: 0, installed: true, downloading: false, custom: true, api: true },
    { id: 'kokoro', name: 'Kokoro', bytes: 0, installed: false, downloading: false, custom: true, api: false },
  );
  voices.voices.push({ model: 'mock', id: 'alloy', name: 'Mock voice', detail: '', installed: true });
  const page = loadPage(handlers({
    speech_voices: () => voices,
    custom_models: () => ({ models: [modelStatus(MOCK)], stt: [PARAKEET_CHOICE] }),
  }), 'models');
  await flush();
  expect(page.el('h-models').scrolled).toBe(1);
  expect(page.el('tts-model').children.map((o) => o.textContent)).toEqual(['Windows voices', 'Supertonic (download, 85 MB)', 'Mock voice (API)', 'Kokoro (not ready)']);
  page.el('tts-model').value = 'mock';
  page.el('tts-model').fire('change');
  expect([page.el('tts-voice').hidden, page.el('tts-voice-text').hidden]).toEqual([true, false]);
  expect(page.el('tts-voice-options').children.map((o) => o.value)).toEqual(['alloy']);
  expect(page.el('tts-voice-text').placeholder).toBe('Its own voice (alloy)');
  expect(page.el('tts-msg').textContent).toContain('Voices send the text of replies to 127.0.0.1:8880.');
  page.el('tts-voice-text').value = ' nova ';
  expect((await submit(page)).tts).toEqual({ model: 'mock', voice: 'nova' });

  page.el('tts-model').value = 'kokoro';
  page.el('tts-model').fire('change');
  expect([page.el('tts-voice').hidden, page.el('tts-voice-text').hidden]).toEqual([false, true]);
  expect(page.el('tts-download').hidden).toBe(true);
  expect(page.el('tts-preview').disabled).toBe(true);
  expect(page.el('tts-msg').textContent).toBe('Not ready yet: it is checked in the background (see Models).');
  expect((await submit(page)).tts).toEqual({ model: 'mock', voice: 'nova' });
});
