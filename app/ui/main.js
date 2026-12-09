'use strict';

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

/** The settings as loaded or last saved; the form edits a copy. */
let settings = null;
/** The push-to-talk key in the form ("F13", "Ctrl+Alt+Space"), or null. */
let pttKey = null;
/** True while "Set key" waits for a key press. */
let recording = false;
/** True once the sensitivity slider was moved; until then Save keeps the stored value (the
 * slider would round it to its 0.05 step). */
let sensitivityMoved = false;
/** The two-box list editors: your phrases (`say`, `does`) and the words speech-to-text mishears
 * (`stt.replacements`: `heard`, `means`). `rows` are `{ li, a, b }`, the last two being the
 * row's text inputs. */
const LISTS = {
  phrases: {
    add: 'phrase-add', keys: ['say', 'does'], labels: ['When I say', 'Do'], placeholders: ['kill it', 'stop'],
    remove: 'Remove this phrase', rows: [],
  },
  replacements: {
    add: 'replacement-add', keys: ['heard', 'means'], labels: ['Heard', 'Means'], placeholders: ['inspect report', 'inspectionreport2'],
    remove: 'Remove this correction', rows: [],
  },
};

const KIND_LABELS = {
  prompt: 'sent',
  wakeRejected: 'wake word not confirmed',
  cancelled: 'cancelled',
  empty: 'nothing to send',
  noSpeech: 'no speech',
  noTarget: 'no omp session',
  learned: 'shortcut',
  command: 'command',
  ui: 'screen',
  error: 'error',
};

/** Keys the hotkey parser knows by their KeyboardEvent.code (letters, digits, F-keys and numpad
 * digits are matched by pattern in `hotkeyName`). */
const HOTKEY_CODES = new Set([
  'Backquote', 'Backslash', 'BracketLeft', 'BracketRight', 'Comma', 'Equal', 'Minus', 'Period',
  'Quote', 'Semicolon', 'Slash', 'Backspace', 'CapsLock', 'Enter', 'Space', 'Tab', 'Delete',
  'End', 'Home', 'Insert', 'PageDown', 'PageUp', 'Pause', 'PrintScreen', 'ScrollLock',
  'ArrowDown', 'ArrowLeft', 'ArrowRight', 'ArrowUp', 'NumLock', 'NumpadAdd', 'NumpadDecimal',
  // Not NumpadEnter / NumpadEqual: global-hotkey registers them as Enter and E.
  'NumpadDivide', 'NumpadMultiply', 'NumpadSubtract',
  'AudioVolumeDown', 'AudioVolumeUp', 'AudioVolumeMute', 'MediaPlayPause', 'MediaStop',
  'MediaTrackNext', 'MediaTrackPrevious',
]);

const MODIFIER_KEYS = new Set(['Control', 'Alt', 'AltGraph', 'Shift', 'Meta', 'OS']);

/** The hotkey parser's name for a KeyboardEvent.code, or null if it can't be used. */
function hotkeyName(code) {
  const letterOrDigit = /^(?:Key([A-Z])|Digit([0-9]))$/.exec(code);
  if (letterOrDigit) return letterOrDigit[1] ?? letterOrDigit[2];
  if (/^F(?:[1-9]|1[0-9]|2[0-4])$/.test(code) || /^Numpad[0-9]$/.test(code)) return code;
  return HOTKEY_CODES.has(code) ? code : null;
}

function showPttKey() {
  $('ptt-key').textContent = pttKey ?? 'None';
}

function pttMessage(text, isError = false) {
  const el = $('ptt-msg');
  el.textContent = text;
  el.className = isError ? 'hint error' : 'hint';
}

function setRecording(on) {
  recording = on;
  const button = $('ptt-set');
  button.classList.toggle('recording', on);
  button.textContent = on ? 'Press a key…' : 'Set key';
}

function startRecording() {
  setRecording(true);
  pttMessage('Press the key to use, with any modifiers. Esc cancels.');
}

function cancelRecording() {
  if (!recording) return;
  setRecording(false);
  pttMessage('');
}

function onPttKeydown(e) {
  if (!recording) return;
  // Swallowed, so Enter or Space doesn't press the button again.
  e.preventDefault();
  e.stopPropagation();
  if (e.repeat || MODIFIER_KEYS.has(e.key)) return;
  if (e.key === 'Escape') {
    cancelRecording();
    return;
  }
  const name = hotkeyName(e.code);
  if (!name) {
    pttMessage(`${e.code || e.key} can't be used. Press another key, or Esc to cancel.`, true);
    return;
  }
  const mods = [];
  if (e.ctrlKey) mods.push('Ctrl');
  if (e.altKey) mods.push('Alt');
  if (e.shiftKey) mods.push('Shift');
  if (e.metaKey) mods.push('Super');
  pttKey = [...mods, name].join('+');
  setRecording(false);
  showPttKey();
  pttMessage(`Key set to ${pttKey}. Save to use it.`);
}

function clearPttKey() {
  setRecording(false);
  pttKey = null;
  showPttKey();
  pttMessage('Key cleared. Save to turn push-to-talk off.');
}

function wakePhrases() {
  return (settings?.wakeWords ?? []).filter((w) => w.enabled !== false).map((w) => w.phrase);
}

function showState(state) {
  const el = $('status');
  const phrases = wakePhrases().map((p) => `"${p}"`).join(' or ');
  let text;
  let cls = '';
  switch (state?.kind) {
    case 'loading': text = 'Loading speech models…'; break;
    case 'listening': text = phrases ? `Listening for ${phrases}` : 'Listening'; cls = 'ok'; break;
    case 'capturing': text = 'Listening to you…'; cls = 'ok'; break;
    case 'transcribing': text = 'Transcribing…'; cls = 'ok'; break;
    case 'muted': text = 'Muted'; cls = 'warn'; break;
    case 'asleep': text = 'Asleep: say "wake up"'; cls = 'warn'; break;
    case 'needsSetup': text = `Setup needed: ${state.detail}`; cls = 'warn'; break;
    case 'error': text = `Error: ${state.detail}`; cls = 'error'; break;
    default: text = 'Unknown state';
  }
  el.textContent = text;
  el.className = `status ${cls}`.trim();
}

function setChecked(id, value, fallback) {
  $(id).checked = value ?? fallback;
}

function phraseInput(value, label, placeholder) {
  const input = document.createElement('input');
  input.type = 'text';
  input.value = value;
  input.placeholder = placeholder;
  input.autocomplete = 'off';
  input.spellcheck = false;
  input.setAttribute('aria-label', label);
  return input;
}

/** Adds a row to the list editor `name` (a key of LISTS); `focus` puts the cursor in its
 * first box. */
function addRow(name, first, second, focus = false) {
  const list = LISTS[name];
  const li = document.createElement('li');
  const row = {
    li,
    a: phraseInput(first, list.labels[0], list.placeholders[0]),
    b: phraseInput(second, list.labels[1], list.placeholders[1]),
  };
  const remove = document.createElement('button');
  remove.type = 'button';
  remove.className = 'small';
  remove.textContent = 'Remove';
  remove.setAttribute('aria-label', list.remove);
  remove.addEventListener('click', () => {
    list.rows = list.rows.filter((r) => r !== row);
    $(name).replaceChildren(...list.rows.map((r) => r.li));
    // The button is gone: keep the keyboard in the editor.
    $(list.add).focus();
  });
  li.append(row.a, row.b, remove);
  list.rows.push(row);
  $(name).append(li);
  if (focus) row.a.focus();
}

/** Fills the list editor `name` with `items` (objects with its two keys). */
function fillRows(name, items) {
  const list = LISTS[name];
  list.rows = [];
  $(name).replaceChildren();
  for (const item of items) addRow(name, item[list.keys[0]] ?? '', item[list.keys[1]] ?? '');
}

/** The list editor's items, trimmed. A row left blank is no item; a half-filled one is kept, so
 * Save says what is missing. */
function rowItems(name) {
  const [first, second] = LISTS[name].keys;
  return LISTS[name].rows
    .map((r) => ({ [first]: r.a.value.trim(), [second]: r.b.value.trim() }))
    .filter((item) => item[first] || item[second]);
}

/** The models omp can use (`{ key, name }`, key = provider/id) as the tray menu last read them;
 * null while no omp session could list them. */
let models = null;
/** The quick models an empty list stands for: the newest Opus, Sonnet and Haiku. */
let newestModels = [];
/** The quick model editor's rows: `{ li, input }`. */
let quickRows = [];

/** Adds a row to the quick model editor; `focus` puts the cursor in it. */
function addQuickRow(value, focus = false) {
  const li = document.createElement('li');
  const row = { li, input: phraseInput(value, 'Quick model', 'anthropic/claude-sonnet-5-5') };
  row.input.addEventListener('input', showModelOptions);
  const remove = document.createElement('button');
  remove.type = 'button';
  remove.className = 'small';
  remove.textContent = 'Remove';
  remove.setAttribute('aria-label', 'Remove this quick model');
  remove.addEventListener('click', () => {
    quickRows = quickRows.filter((r) => r !== row);
    $('quick-models').replaceChildren(...quickRows.map((r) => r.li));
    showModelOptions();
    $('quick-model-add').focus();
  });
  li.append(row.input, remove);
  quickRows.push(row);
  $('quick-models').append(li);
  if (focus) row.input.focus();
}

function fillQuickRows(items) {
  quickRows = [];
  $('quick-models').replaceChildren();
  for (const item of items) addQuickRow(item);
  showModelOptions();
}

/** The quick models in the editor, trimmed, without blank rows. */
function quickItems() {
  return quickRows.map((r) => r.input.value.trim()).filter(Boolean);
}

/** A model's name by its provider/id (any case), or null when omp can't use it (or no list). */
function modelName(key) {
  return models?.find((m) => m.key.toLowerCase() === key.toLowerCase())?.name ?? null;
}

/** The model box's choices, kept in step with the quick model editor: the quick models (or the
 * newest of each family while none are listed), then every other model omp can use. */
function showModelOptions() {
  const listed = quickItems();
  const quick = listed.length ? listed : newestModels;
  const label = (key) => `${modelName(key) ?? key} (quick)`;
  const options = quick.map((key) => option(key, label(key)));
  for (const m of models ?? []) {
    if (!quick.some((key) => key.toLowerCase() === m.key.toLowerCase())) options.push(option(m.key, m.name));
  }
  $('model-options').replaceChildren(...options);
  const newest = newestModels.map((key) => modelName(key) ?? key).join(', ');
  $('quick-default').textContent = newest
    ? `Empty: the newest Opus, Sonnet and Haiku omp can use (now ${newest}).`
    : 'Empty: the newest Opus, Sonnet and Haiku omp can use.';
}

/** The models omp can use, for the model box (none while no omp session runs). */
async function loadModelOptions() {
  try {
    const loaded = await invoke('interpreter_models');
    models = loaded.models;
    newestModels = loaded.newest;
  } catch (e) {
    console.error(e);
  }
  showModelOptions();
}

function fillForm() {
  const wake = settings.wakeWords?.[0];
  $('wake-phrase').value = wake?.phrase ?? '';
  $('sensitivity').value = String(wake?.sensitivity ?? 0.5);
  sensitivityMoved = false;
  $('end-word').value = settings.listening?.endWord ?? '';
  $('max-utterance').value = String(settings.listening?.maxUtteranceS ?? 60);
  $('follow-up').value = String(settings.listening?.followUpS ?? 6);
  setChecked('barge-in', settings.listening?.bargeIn, true);
  setChecked('save-wake-audio', settings.privacy?.saveWakeAudio, false);
  setChecked('tones', settings.feedback?.tones, false);
  setChecked('speech', settings.feedback?.speech, true);
  $('speech-rate').value = String(settings.feedback?.speechRate ?? 1);
  $('summarize-over').value = String(settings.feedback?.summarizeOverChars ?? 400);
  showVoiceOptions(settings.tts);
  showSttChoices(settings.stt?.model ?? PARAKEET);
  setChecked('answer-dialogs', settings.omp?.answerDialogs, true);
  $('announce-questions').value = settings.omp?.announceQuestions ?? 'never';
  setChecked('done-sound', settings.omp?.doneSound, false);
  setChecked('tern-enabled', settings.tern?.enabled, true);
  setChecked('tern-confirm', settings.tern?.confirmRun, true);
  setChecked('start-at-login', settings.app?.startAtLogin, true);
  setChecked('interpreter-enabled', settings.interpreter?.enabled, true);
  $('interpreter-speak').value = settings.interpreter?.speak ?? 'answers';
  setChecked('interpreter-learn', settings.interpreter?.learn, true);
  setChecked('interpreter-memory', settings.interpreter?.memory, true);
  setChecked('interpreter-commands', settings.interpreter?.commands, true);
  $('interpreter-model').value = settings.interpreter?.model ?? '';
  $('interpreter-thinking').value = settings.interpreter?.thinking ?? '';
  fillQuickRows(settings.interpreter?.quickModels ?? []);
  fillRows('phrases', settings.phrases ?? []);
  fillRows('replacements', settings.stt?.replacements ?? []);
  pttKey = settings.hotkeys?.pushToTalk ?? null;
  showPttKey();
  $('ptt-mode').value = settings.hotkeys?.pushToTalkMode ?? 'hold';
}

function option(value, label) {
  const o = document.createElement('option');
  o.value = value;
  o.textContent = label;
  return o;
}

async function loadMicrophones() {
  const select = $('microphone');
  const current = settings.audio?.inputDevice ?? 'default';
  let mics = [];
  try {
    mics = await invoke('list_microphones');
  } catch (e) {
    console.error(e);
  }
  select.replaceChildren(option('default', 'Windows default'));
  let selected = current === 'default' ? 'default' : null;
  for (const m of mics) {
    select.append(option(m.id, m.name));
    if (m.id === current || m.name === current) selected = m.id;
  }
  if (selected === null) {
    select.append(option(current, `${current} (not connected)`));
    selected = current;
  }
  select.value = selected;
}

/** The loaded settings with the form's values applied. */
function collect() {
  const next = structuredClone(settings);
  const phrase = $('wake-phrase').value.trim();
  const sensitivity = Number($('sensitivity').value);
  next.wakeWords = next.wakeWords ?? [];
  if (!phrase) {
    next.wakeWords.splice(0, 1);
  } else if (next.wakeWords.length) {
    next.wakeWords[0] = { ...next.wakeWords[0], phrase };
    if (sensitivityMoved) next.wakeWords[0].sensitivity = sensitivity;
  } else {
    next.wakeWords.push({ phrase, sensitivity, enabled: true });
  }
  next.listening = {
    ...next.listening,
    endWord: $('end-word').value.trim(),
    maxUtteranceS: Number($('max-utterance').value),
    followUpS: Number($('follow-up').value),
    bargeIn: $('barge-in').checked,
  };
  // Until the microphone list has loaded the select is empty: keep the stored device.
  const inputDevice = $('microphone').value || (settings.audio?.inputDevice ?? 'default');
  next.audio = { ...next.audio, inputDevice };
  next.feedback = {
    ...next.feedback,
    tones: $('tones').checked,
    speech: $('speech').checked,
    speechRate: Number($('speech-rate').value),
    summarizeOverChars: Number($('summarize-over').value),
  };
  // A model not on this PC yet is picked by its Download button, once it is in place: until
  // then Save keeps the stored voice.
  const ttsModel = $('tts-model').value;
  if (ttsModel && speechModel(ttsModel)?.installed) next.tts = { ...next.tts, model: ttsModel, voice: ttsVoice() };
  next.omp = {
    ...next.omp,
    answerDialogs: $('answer-dialogs').checked,
    announceQuestions: $('announce-questions').value,
    doneSound: $('done-sound').checked,
  };
  next.tern = { ...next.tern, enabled: $('tern-enabled').checked, confirmRun: $('tern-confirm').checked };
  next.app = { ...next.app, startAtLogin: $('start-at-login').checked };
  next.privacy = { ...next.privacy, saveWakeAudio: $('save-wake-audio').checked };
  next.interpreter = {
    ...next.interpreter,
    enabled: $('interpreter-enabled').checked,
    speak: $('interpreter-speak').value,
    learn: $('interpreter-learn').checked,
    memory: $('interpreter-memory').checked,
    commands: $('interpreter-commands').checked,
    model: $('interpreter-model').value.trim(),
    thinking: $('interpreter-thinking').value,
    quickModels: quickItems(),
  };
  next.phrases = rowItems('phrases');
  next.stt = { ...next.stt, replacements: rowItems('replacements') };
  // Until the choices have loaded the box is empty: the stored model stays. Written only when
  // changed, so settings without it stay as they are.
  const sttModel = $('stt-model').value;
  if (sttModel && sttModel !== (next.stt.model ?? PARAKEET)) next.stt.model = sttModel;
  next.hotkeys = { ...next.hotkeys, pushToTalk: pttKey, pushToTalkMode: $('ptt-mode').value };
  return next;
}

/** Why Save is refused until the settings are reloaded (list rows kept over a voice change of
 * that list); null when it isn't. */
let staleNote = null;

/** A save refused because the settings changed since this window loaded them: the note, and a
 * Reload button. */
function showStale(text) {
  const msg = $('save-msg');
  msg.className = 'save-msg error';
  msg.textContent = text;
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'small';
  button.textContent = 'Reload';
  button.addEventListener('click', reload);
  msg.append(button);
}

/** Loads the settings saved now into the form, dropping unsaved edits. */
async function reload() {
  const loaded = await invoke('get_settings');
  settings = loaded.settings;
  staleNote = null;
  fillForm();
  const msg = $('save-msg');
  msg.className = 'save-msg';
  msg.textContent = 'Reloaded.';
  await loadMicrophones();
}

async function save(event) {
  event.preventDefault();
  await saveSettings(collect());
}

/** Saves `next` from the form (Save, or Add model with the model added), with the form's
 * starting settings as `base`; the result shows by Save. Null when it was saved, else why not. */
async function saveSettings(next) {
  if (staleNote) {
    showStale(staleNote);
    return staleNote;
  }
  const button = $('save');
  const msg = $('save-msg');
  button.disabled = true;
  msg.className = 'save-msg';
  msg.textContent = 'Saving…';
  try {
    // `base`: what the form started from; the app refuses the save when that changed since.
    await invoke('save_settings', { settings: next, base: settings });
    settings = next;
    $('load-error').hidden = true;
    pttMessage('');
    msg.className = 'save-msg ok';
    msg.textContent = 'Saved.';
    return null;
  } catch (e) {
    const text = String(e);
    // "Saved. …": saved, but the login entry or the push-to-talk key couldn't be set.
    const saved = text.startsWith('Saved.');
    if (saved) {
      settings = next;
      $('load-error').hidden = true;
      pttMessage('');
    }
    if (text.startsWith('Not saved: the settings changed')) showStale(text);
    else {
      msg.className = 'save-msg error';
      msg.textContent = text;
    }
    return saved ? null : text;
  } finally {
    button.disabled = false;
  }
}

function listItem(text, className) {
  const li = document.createElement('li');
  const span = document.createElement('span');
  span.textContent = text;
  if (className) li.className = className;
  li.append(span);
  return li;
}

async function loadOmp() {
  const profiles = $('profiles');
  const sessions = $('sessions');
  let status;
  try {
    status = await invoke('omp_status');
  } catch (e) {
    profiles.replaceChildren(listItem(`Could not check: ${e}`, 'muted'));
    sessions.replaceChildren();
    return;
  }

  if (!status.profiles.length) {
    profiles.replaceChildren(listItem('omp was not found on this PC.', 'muted'));
  } else {
    profiles.replaceChildren(...status.profiles.map((p) => {
      const state = p.current ? 'installed' : p.installed ? 'older version installed' : 'not installed';
      const li = listItem(`${p.name}: ${state}`);
      if (!p.current) {
        const b = document.createElement('button');
        b.type = 'button';
        b.className = 'small';
        b.textContent = p.installed ? 'Update' : 'Install';
        b.setAttribute('aria-label', `${b.textContent} the bridge in the ${p.name} profile`);
        b.addEventListener('click', () => installBridge(p.name, b));
        li.append(b);
      }
      return li;
    }));
  }

  if (!status.sessions.length) {
    sessions.replaceChildren(listItem('No omp sessions running.', 'muted'));
  } else {
    sessions.replaceChildren(...status.sessions.map((s) => listItem(`${s.folder}: ${s.state}`)));
  }
}

async function installBridge(profile, button) {
  const msg = $('bridge-msg');
  button.disabled = true;
  try {
    await invoke('install_bridge', { profile });
    msg.textContent = `Installed in ${profile}. Restart omp sessions there to connect.`;
  } catch (e) {
    msg.textContent = `Could not install: ${e}`;
  }
  await loadOmp();
}

/** The learned shortcuts, each with a Remove button. */
async function loadLearned() {
  const list = $('learned');
  let shortcuts;
  try {
    shortcuts = await invoke('learned_shortcuts');
  } catch (e) {
    list.replaceChildren(listItem(`Could not read them: ${e}`, 'muted'));
    return;
  }
  $('learned-forget-all').hidden = !shortcuts.length;
  if (!shortcuts.length) {
    list.replaceChildren(listItem('None yet.', 'muted'));
    return;
  }
  list.replaceChildren(...shortcuts.map((s) => {
    const uses = s.uses === 0 ? 'not used yet' : s.uses === 1 ? 'used once' : `used ${s.uses} times`;
    const li = listItem(`"${s.said}" → ${s.action} (${uses})`);
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'small';
    b.textContent = 'Remove';
    b.setAttribute('aria-label', `Forget the shortcut "${s.said}"`);
    b.addEventListener('click', () => forgetShortcuts(s.id));
    li.append(b);
    return li;
  }));
}

/** Forgets one learned shortcut by id, or all of them with null. */
async function forgetShortcuts(id) {
  try {
    await invoke('forget_shortcuts', { id });
  } catch (e) {
    console.error(e);
  }
  await loadLearned();
}

function cell(text, className) {
  const td = document.createElement('td');
  td.textContent = text;
  if (className) td.className = className;
  return td;
}

function formatTime(iso) {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso ?? '';
  return d.toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

async function loadRecent() {
  let entries = [];
  try {
    entries = await invoke('recent_history', { limit: 20 });
  } catch (e) {
    console.error(e);
  }
  const body = $('recent');
  if (!entries.length) {
    const tr = document.createElement('tr');
    const td = cell('Nothing yet.', 'muted');
    td.colSpan = 4;
    tr.append(td);
    body.replaceChildren(tr);
    return;
  }
  body.replaceChildren(...entries.map((e) => {
    const tr = document.createElement('tr');
    let result = e.result ?? KIND_LABELS[e.kind] ?? e.kind ?? '';
    // Done by a learned shortcut, without the interpreter.
    if (e.kind === 'learned' && e.result) result = `shortcut: ${result}`;
    // What is on screen, Tern's window or this window, by voice.
    if (e.kind === 'ui' && e.result) result = `screen: ${result}`;
    tr.append(
      cell(formatTime(e.time), 'time'),
      cell(e.transcript ?? e.text ?? e.wakeTranscript ?? '—', 'heard'),
      cell(e.target ?? '—'),
      // The interpreter's reply, which may not have been read aloud.
      cell(e.reply ? `${result}: ${e.reply}` : result),
    );
    return tr;
  }));
}

/** Megabytes (10^6 bytes), rounded. */
const mb = (bytes) => Math.round(bytes / 1e6);

/** The speech models section: shown while a model is missing, with the download size. */
async function loadModels() {
  const section = $('setup');
  let status;
  try {
    status = await invoke('models_status');
  } catch (e) {
    section.hidden = false;
    $('models-msg').textContent = `Could not check the models: ${e}`;
    return;
  }
  section.hidden = !status.missing.length && !status.downloading;
  if (section.hidden) return;
  $('setup-text').textContent = `Not on this PC yet: ${status.missing.join(', ')}.`;
  const button = $('models-download');
  button.textContent = `Download models (about ${mb(status.bytes)} MB)`;
  button.disabled = status.downloading;
  if (status.downloading) $('models-msg').textContent = 'Downloading…';
}

/** A `models-download` event: bytes done of the whole download. */
function showDownload(p) {
  if (typeof p?.done !== 'number' || !p.total) return;
  const bar = $('models-progress');
  bar.hidden = false;
  bar.value = Math.floor((p.done * 100) / p.total);
  $('models-msg').textContent = p.done >= p.total
    ? 'Checking and unpacking…'
    : `Downloading… ${mb(p.done)} of ${mb(p.total)} MB`;
}

/** Downloads the missing models; the app starts listening once they are in place. */
async function downloadModels() {
  const button = $('models-download');
  const msg = $('models-msg');
  button.disabled = true;
  msg.className = 'hint';
  msg.textContent = 'Downloading…';
  try {
    await invoke('download_models');
    msg.textContent = 'Downloaded. Starting…';
  } catch (e) {
    msg.className = 'hint error';
    msg.textContent = `Download stopped: ${e} Click the button to go on where it stopped.`;
    button.disabled = false;
  }
  $('models-progress').hidden = true;
  await loadModels();
}

/** The speech models (`{ id, name, bytes, installed, downloading }`, Windows first) and every
 * voice of each (`{ model, id, name, detail, installed }`). */
let speech = { models: [], voices: [] };

const speechModel = (id) => speech.models.find((m) => m.id === id);

/** The Voice model box's label for speech model `m`. */
function speechModelLabel(m) {
  if (m.custom) return m.api ? `${m.name} (API)` : m.installed ? m.name : `${m.name} (not ready)`;
  return m.installed ? m.name : `${m.name} (${m.downloading ? 'downloading' : `download, ${mb(m.bytes)} MB`})`;
}

/** The voice boxes showing `tts` (`{ model, voice }`; "" is the model's default). A stored
 * model or voice this PC doesn't list is shown as such (once the list has loaded). */
function showVoiceOptions(tts) {
  const model = tts?.model ?? 'windows';
  const modelOptions = speech.models.map((m) => option(m.id, speechModelLabel(m)));
  if (!speechModel(model)) modelOptions.push(option(model, speech.models.length ? `${model} (not on this PC)` : model));
  $('tts-model').replaceChildren(...modelOptions);
  $('tts-model').value = model;
  showVoices(model, tts?.voice ?? '');
}

/** The voice in the Voice box: typed for a cloud API model ("" its own voice), else chosen. */
function ttsVoice() {
  return speechModel($('tts-model').value)?.api ? $('tts-voice-text').value.trim() : $('tts-voice').value;
}

/** The Voice box for `model`, showing `voice`; the Download and Preview buttons for it. A cloud
 * API model's voice is typed (its list is often unknown), with the voices known offered. */
function showVoices(model, voice) {
  const m = speechModel(model);
  const known = speech.voices.filter((v) => v.model === model);
  const typed = !!m?.api;
  $('tts-voice').hidden = typed;
  $('tts-voice-text').hidden = !typed;
  if (typed) {
    $('tts-voice-options').replaceChildren(...known.map((v) => option(v.id, v.name)));
    $('tts-voice-text').value = voice;
    $('tts-voice-text').placeholder = known[0] ? `Its own voice (${known[0].id})` : 'Its own voice';
  } else {
    const options = [option('', "The model's default")];
    for (const v of known) options.push(option(v.id, v.detail ? `${v.name} (${v.detail})` : v.name));
    if (voice && !options.some((o) => o.value === voice)) {
      options.push(option(voice, speech.models.length ? `${voice} (not on this PC)` : voice));
    }
    $('tts-voice').replaceChildren(...options);
    $('tts-voice').value = voice;
  }
  // A custom model is downloaded in the Models section.
  const missing = !!m && !m.installed && !m.custom;
  $('tts-download').hidden = !missing;
  $('tts-download').disabled = !!m?.downloading;
  $('tts-download').textContent = m ? `Download (${mb(m.bytes)} MB)` : 'Download';
  $('tts-preview').disabled = !!m && !m.installed;
}

/** The voices, for the voice boxes. */
async function loadVoices() {
  try {
    speech = await invoke('speech_voices');
  } catch (e) {
    console.error(e);
    $('tts-msg').textContent = `Could not list the voices: ${e}`;
  }
  showVoiceOptions(settings?.tts);
}

/** A `voice-download` event: bytes done of the speech model's download, or how it ended. */
function showVoiceDownload(p) {
  if (typeof p?.model !== 'string') return;
  const bar = $('tts-progress');
  const msg = $('tts-msg');
  if ('error' in p) {
    bar.hidden = true;
    msg.className = p.error ? 'hint error' : 'hint';
    msg.textContent = p.error ? `Download stopped: ${p.error}` : 'Downloaded: the voice changes at the next sentence.';
    loadVoices();
    return;
  }
  if (!p.total) return;
  bar.hidden = false;
  bar.value = Math.floor((p.done * 100) / p.total);
  msg.className = 'hint';
  msg.textContent = p.done >= p.total ? 'Checking and unpacking…' : `Downloading… ${mb(p.done)} of ${mb(p.total)} MB`;
}

/** Downloads the chosen voice model; the app picks it, with the voice shown, once it is in
 * place (the settings event shows it here). */
async function downloadVoice() {
  const [model, voice] = [$('tts-model').value, ttsVoice()];
  $('tts-download').disabled = true;
  $('tts-msg').className = 'hint';
  $('tts-msg').textContent = 'Downloading…';
  try {
    await invoke('download_voice', { model, voice });
  } catch (e) {
    $('tts-msg').className = 'hint error';
    $('tts-msg').textContent = `Download stopped: ${e}`;
    $('tts-download').disabled = false;
  }
}

/** Says one sentence in the voice shown (the user's ears only). */
async function previewVoice() {
  try {
    await invoke('preview_voice', { model: $('tts-model').value, voice: ttsVoice() });
  } catch (e) {
    $('tts-msg').className = 'hint error';
    $('tts-msg').textContent = `Could not preview: ${e}`;
  }
}

/** `stt.model`'s default: Parakeet, on this PC. */
const PARAKEET = 'parakeet';
/** The base URL an API model uses when its own is empty. */
const API_DEFAULTS = { openai: 'https://api.openai.com/v1', elevenlabs: 'https://api.elevenlabs.io' };
/** Ids the built-in models have: no custom model may take them. */
const BUILT_IN_IDS = ['windows', 'supertonic', PARAKEET];
const SOURCE_LABELS = { openai: 'OpenAI-compatible API', elevenlabs: 'ElevenLabs', local: 'on this PC' };
const SLOT_LABELS = { tts: 'Voice', stt: 'Speech-to-text' };
const STATE_LABELS = {
  ready: 'ready',
  checking: 'checking…',
  failed: 'failed its check',
  notChecked: 'not checked yet',
  downloading: 'downloading…',
  notDownloaded: 'not downloaded',
  invalid: "can't be used",
};

/** The custom models of the saved settings (`{ id, name, slot, source, destination, keySaved,
 * state, detail, inUse }`) and the speech-to-text choices (`{ id, name, ready, api }`, Parakeet
 * first); null until read. */
let custom = null;
/** Each custom model's last message (`{ text, error }`) by id, and the element showing it. */
const modelNotes = new Map();
const noteElements = new Map();
/** True once the Add form's id was typed: the name no longer makes it. */
let idTyped = false;

/** A model id made from its name: lower case, a-z 0-9 and single dashes, at most 48. */
function slugify(name) {
  return name.normalize('NFKD').replace(/[\u0300-\u036f]/g, '').toLowerCase()
    .replace(/[^a-z0-9]+/g, '-').replace(/^-+/, '').slice(0, 48).replace(/-+$/, '');
}

/** Where an API model sends to, as the privacy line says it: "OpenAI" only for api.openai.com,
 * "ElevenLabs" only for api.elevenlabs.io, else the host (and port when it isn't the default:
 * "api.groq.com", "127.0.0.1:8880"), whatever the source; null when its base URL can't be read. */
function destination(source, baseUrl) {
  if (!API_DEFAULTS[source]) return null;
  try {
    const host = new URL(baseUrl || API_DEFAULTS[source]).host.toLowerCase();
    if (host === 'api.openai.com') return 'OpenAI';
    if (host === 'api.elevenlabs.io') return 'ElevenLabs';
    return host;
  } catch {
    return null;
  }
}

const privacyLine = (to) => `Speech-to-text sends your recorded commands to ${to}; voices send the text of replies to ${to}.`;

/** The custom model `id` of the saved settings. */
const savedModel = (id) => (settings?.models?.custom ?? []).find((m) => m.id === id) ?? null;

/** What the Add form holds, trimmed (the key is read on its own, only when it is sent). */
function addForm() {
  return {
    source: $('am-source').value,
    slot: $('am-slot').value,
    name: $('am-name').value.trim(),
    id: $('am-id').value.trim(),
    baseUrl: $('am-base').value.trim(),
    model: $('am-model').value.trim(),
    voice: $('am-voice').value.trim(),
    location: $('am-location').value.trim(),
  };
}

const isUrl = (text) => /^https?:\/\//i.test(text);

/** Why the Add form `f` can't be added (the app checks it again when saving), or null. */
function checkAddForm(f, takenIds) {
  if (!f.id) return 'Give it a name (or an id).';
  if (f.id.length > 48 || !/^[a-z0-9][a-z0-9-]*$/.test(f.id)) return 'The id takes 1 to 48 of a-z, 0-9 and -, starting with a letter or a digit.';
  if (BUILT_IN_IDS.includes(f.id)) return `${f.id} is a built-in model's id: pick another.`;
  if (takenIds.includes(f.id)) return `There is a model with the id ${f.id} already.`;
  if (f.name.length > 60) return 'The name is at most 60 characters.';
  if (f.source === 'local') {
    if (!f.location) return 'Give the model folder, or the link to its archive.';
    if (isUrl(f.location)) return null;
    if (/^[\\/]{2}/.test(f.location)) return 'A folder on a network share can\'t be used: copy it to this PC.';
    if (!/^[a-zA-Z]:[\\/]/.test(f.location)) return 'Give the folder\'s full path (like D:\\models\\whisper), or an http(s):// link.';
    return null;
  }
  if (f.baseUrl && (!isUrl(f.baseUrl) || /\s/.test(f.baseUrl))) return 'The base URL starts with https:// (http:// for a server on this PC).';
  if (f.source === 'openai' && !f.model) return f.slot === 'stt' ? 'Give the model, e.g. whisper-large-v3.' : 'Give the model, e.g. tts-1.';
  if (f.slot === 'tts' && !f.voice) return f.source === 'openai' ? 'Give the voice, e.g. alloy.' : 'Give the voice (its id).';
  return null;
}

/** The `models.custom` entry for the Add form `f`: no key, and no empty optional field. */
function entryFrom(f) {
  const entry = { id: f.id, name: f.name || f.id, slot: f.slot, source: f.source };
  if (f.source === 'local') {
    if (isUrl(f.location)) entry.url = f.location;
    else entry.path = f.location;
    return entry;
  }
  if (f.baseUrl) entry.baseUrl = f.baseUrl;
  if (f.model) entry.model = f.model;
  if (f.slot === 'tts' && f.voice) entry.voice = f.voice;
  return entry;
}

/** Settings `s` without custom model `id`: a choice that named it goes back to Parakeet or the
 * Windows default voice (what the app saves when it is removed). */
function withoutModel(s, id) {
  const next = structuredClone(s);
  next.models = { ...next.models, custom: (next.models?.custom ?? []).filter((m) => m.id !== id) };
  if (next.stt?.model === id) next.stt = { ...next.stt, model: PARAKEET };
  if (next.tts?.model === id) next.tts = { ...next.tts, model: 'windows', voice: '' };
  return next;
}

/** The Add form's boxes for its source and slot, and the privacy line for an API. */
function showAddForm() {
  const f = addForm();
  const api = f.source !== 'local';
  $('am-api').hidden = !api;
  $('am-local').hidden = api;
  $('am-voice-row').hidden = f.slot !== 'tts';
  $('am-base').placeholder = API_DEFAULTS[f.source] ?? '';
  $('am-model').placeholder = f.source === 'elevenlabs' ? 'Optional' : f.slot === 'stt' ? 'whisper-large-v3' : 'tts-1';
  $('am-voice').placeholder = f.source === 'elevenlabs' ? 'A voice id' : 'alloy';
  const to = api ? destination(f.source, f.baseUrl) : null;
  $('am-privacy').textContent = to ? privacyLine(to) : '';
}

/** Empties the Add form after a model was added. */
function resetAddForm() {
  for (const id of ['am-name', 'am-id', 'am-base', 'am-model', 'am-voice', 'am-key', 'am-location']) $(id).value = '';
  $('am-model-options').replaceChildren();
  $('am-voice-options').replaceChildren();
  idTyped = false;
  showAddForm();
}

function addMessage(text, isError = false) {
  $('am-msg').className = isError ? 'hint error' : 'hint';
  $('am-msg').textContent = text;
}

/** The API's models and voices for the Add form's lists (with the key typed, if any, for
 * these requests only). */
async function loadApiLists() {
  const f = addForm();
  if (f.source === 'local') return;
  const model = entryFrom({ ...f, id: f.id || 'new-model' });
  const key = $('am-key').value.trim();
  $('am-lists').disabled = true;
  addMessage('Asking the API…');
  try {
    const lists = await invoke('custom_model_lists', { model, key: key || null });
    $('am-model-options').replaceChildren(...lists.models.map((id) => option(id, id)));
    $('am-voice-options').replaceChildren(...lists.voices.map((v) => option(v.id, v.name)));
    const parts = [];
    if (lists.modelsError) parts.push(`Models: ${lists.modelsError}`);
    else parts.push(lists.models.length ? `${lists.models.length} models listed.` : 'No model list: type it in.');
    if (f.slot === 'tts') {
      if (lists.voicesError) parts.push(`Voices: ${lists.voicesError}`);
      else parts.push(lists.voices.length ? `${lists.voices.length} voices listed.` : 'No voice list: type it in.');
    }
    addMessage(parts.join(' '), !!(lists.modelsError || (f.slot === 'tts' && lists.voicesError)));
  } catch (e) {
    addMessage(`Could not ask the API: ${e}`, true);
  } finally {
    $('am-lists').disabled = false;
  }
}

/** Add: checks the form, adds the model to the settings being edited and saves them as Save
 * does; then saves the key typed (never in the settings) and empties its box, and downloads a
 * local model given by URL. */
async function addModel() {
  const f = addForm();
  const why = checkAddForm(f, (settings?.models?.custom ?? []).map((m) => m.id));
  if (why) {
    addMessage(why, true);
    return;
  }
  const entry = entryFrom(f);
  const next = collect();
  next.models = { ...next.models, custom: [...(next.models?.custom ?? []), entry] };
  $('am-add').disabled = true;
  addMessage('Adding…');
  const error = await saveSettings(next);
  $('am-add').disabled = false;
  if (error) {
    addMessage(`Not added: ${error}`, true);
    return;
  }
  const key = entry.source === 'local' ? '' : $('am-key').value.trim();
  resetAddForm();
  let text = entry.source === 'local' && !entry.url
    ? `Added ${entry.name}: it is checked in the background before it is used.`
    : `Added ${entry.name}.`;
  let failed = false;
  if (key) {
    try {
      await invoke('set_api_key', { id: entry.id, key });
      text += ' Key saved.';
    } catch (e) {
      text += ` Its key wasn't saved: ${e} Type it again by the model above.`;
      failed = true;
    }
  }
  addMessage(text, failed);
  await Promise.all([loadCustomModels(), loadVoices()]);
  if (entry.url) await downloadCustomModel(entry);
}

/** Shows `text` under custom model `id` (kept when the list is drawn again). */
function modelNote(id, text, isError = false) {
  modelNotes.set(id, { text, error: isError });
  const el = noteElements.get(id);
  if (el) {
    el.className = isError ? 'hint error' : 'hint';
    el.textContent = text;
  }
}

function smallButton(text, label, onClick) {
  const b = document.createElement('button');
  b.type = 'button';
  b.className = 'small';
  b.textContent = text;
  b.setAttribute('aria-label', label);
  b.addEventListener('click', onClick);
  return b;
}

/** A custom model's second line: where it is, its key, its state. */
function modelDetail(m) {
  const parts = [SOURCE_LABELS[m.source] ?? m.source];
  if (m.destination) parts.push(`sends to ${m.destination}`);
  if (m.source !== 'local') parts.push(m.keySaved ? 'key saved' : 'no key');
  const state = STATE_LABELS[m.state] ?? m.state;
  parts.push(m.detail ? `${state}: ${m.detail}` : state);
  if (m.inUse) parts.push('in use');
  return parts.join(' · ');
}

/** A Test result: how long it took, and what speech-to-text heard. */
function testText(slot, r) {
  if (slot === 'stt') {
    const heard = r.heard ? `heard "${r.heard}"` : 'heard nothing';
    const said = r.said ? ` (the clip says "${r.said}")` : '';
    return `Worked in ${r.latencyMs} ms: ${heard}${said}.`;
  }
  const audio = typeof r.audioSeconds === 'number' ? `: ${r.audioSeconds.toFixed(1)} s of speech` : '';
  return `Worked in ${r.latencyMs} ms${audio}. Preview plays it.`;
}

async function testModel(m, button) {
  if (!savedModel(m.id)) return;
  button.disabled = true;
  modelNote(m.id, 'Testing…');
  try {
    modelNote(m.id, testText(m.slot, await invoke('test_custom_model', { id: m.id })));
  } catch (e) {
    modelNote(m.id, `Test failed: ${e}`, true);
  } finally {
    button.disabled = false;
  }
}

/** Says one sentence in custom voice `m` (the user's ears only). */
async function previewModel(m) {
  try {
    await invoke('preview_voice', { model: m.id, voice: savedModel(m.id)?.voice ?? '' });
  } catch (e) {
    modelNote(m.id, `Could not preview: ${e}`, true);
  }
}

/** Saves the key typed for `m` and empties its box at once: it is never shown again. */
async function saveKey(m, input) {
  const key = input.value.trim();
  input.value = '';
  if (!key) {
    modelNote(m.id, 'Type the key first.', true);
    return;
  }
  try {
    await invoke('set_api_key', { id: m.id, key });
    modelNote(m.id, 'Key saved.');
  } catch (e) {
    modelNote(m.id, `The key wasn't saved: ${e}`, true);
    return;
  }
  await loadCustomModels();
}

async function deleteKey(m) {
  try {
    modelNote(m.id, (await invoke('clear_api_key', { id: m.id })) ? 'Key deleted.' : 'There was no key.');
  } catch (e) {
    modelNote(m.id, `The key wasn't deleted: ${e}`, true);
    return;
  }
  await loadCustomModels();
}

/** Remove, once confirmed: saved as Save does (from the settings the form started from), then
 * its key and downloaded files are deleted. Unsaved edits elsewhere in the form stay. */
async function removeModel(m) {
  modelNote(m.id, 'Removing…');
  let problem = '';
  try {
    await invoke('remove_custom_model', { id: m.id, base: settings });
  } catch (e) {
    const text = String(e);
    if (!text.startsWith('Saved.')) {
      if (text.startsWith('Not saved: the settings changed')) showStale(text);
      modelNote(m.id, `Not removed: ${text}`, true);
      return;
    }
    problem = ` ${text.slice('Saved.'.length).trim()}`;
  }
  modelNotes.delete(m.id);
  showSettings(withoutModel(settings, m.id));
  $('custom-msg').className = problem ? 'hint error' : 'hint';
  $('custom-msg').textContent = `Removed ${m.name}.${problem}`;
  await Promise.all([loadCustomModels(), loadVoices()]);
}

/** A custom model's key box: Save key, and Delete key once one is saved. Enter saves it. */
function keyRow(m) {
  const row = document.createElement('div');
  row.className = 'key-row';
  const input = document.createElement('input');
  input.type = 'password';
  input.autocomplete = 'off';
  input.spellcheck = false;
  input.placeholder = m.keySaved ? 'Type a new key' : 'API key';
  input.setAttribute('aria-label', `API key for ${m.name}`);
  input.addEventListener('keydown', (e) => {
    // Enter saves the key, not the whole form.
    if (e.key !== 'Enter') return;
    e.preventDefault();
    saveKey(m, input);
  });
  row.append(input, smallButton('Save key', `Save the API key for ${m.name}`, () => saveKey(m, input)));
  if (m.keySaved) row.append(smallButton('Delete key', `Delete the API key for ${m.name}`, () => deleteKey(m)));
  return row;
}

/** A custom model's row: name and slot; where it is, key and state; Test, Preview (voices),
 * Download (a local model from a URL not in place), Remove with its confirm in the row; the
 * key box for an API one; its last message. */
function customRow(m) {
  const li = document.createElement('li');
  const title = document.createElement('div');
  title.className = 'model-title';
  title.textContent = `${m.name} (${SLOT_LABELS[m.slot] ?? m.slot})`;
  const detail = document.createElement('div');
  detail.className = 'model-detail';
  detail.textContent = modelDetail(m);
  const buttons = document.createElement('div');
  buttons.className = 'key-row';
  const test = smallButton('Test', `Test ${m.name}`, () => testModel(m, test));
  buttons.append(test);
  if (m.slot === 'tts') buttons.append(smallButton('Preview', `Hear ${m.name}`, () => previewModel(m)));
  const model = savedModel(m.id);
  if (model?.url && (m.state === 'notDownloaded' || m.state === 'failed')) {
    buttons.append(smallButton('Download', `Download ${m.name}`, () => downloadCustomModel(model)));
  }
  // Remove asks here, in the window: the row's buttons make way for the question.
  const confirm = document.createElement('div');
  confirm.className = 'key-row confirm';
  confirm.hidden = true;
  const question = document.createElement('span');
  question.textContent = `Remove ${m.name} and delete its key and downloaded files?`;
  const remove = smallButton('Remove', `Remove ${m.name}`, () => {
    buttons.hidden = true;
    confirm.hidden = false;
    cancel.focus();
  });
  const cancel = smallButton('Cancel', `Keep ${m.name}`, () => {
    confirm.hidden = true;
    buttons.hidden = false;
    remove.focus();
  });
  confirm.append(question, smallButton('Remove', `Remove ${m.name} now`, () => removeModel(m)), cancel);
  buttons.append(remove);
  li.append(title, detail, buttons, confirm);
  if (m.source !== 'local') li.append(keyRow(m));
  const note = document.createElement('p');
  note.setAttribute('role', 'status');
  const last = modelNotes.get(m.id);
  note.className = last?.error ? 'hint error' : 'hint';
  note.textContent = last?.text ?? '';
  noteElements.set(m.id, note);
  li.append(note);
  return li;
}

function showCustomModels() {
  noteElements.clear();
  const models = custom?.models ?? [];
  $('custom-models').replaceChildren(...(models.length ? models.map(customRow) : [listItem('None yet: add one below.', 'muted')]));
}

/** A speech-to-text choice as the box shows it. */
const sttLabel = (c) => `${c.name}${c.api ? ' (API)' : ''}${c.ready ? '' : ' (not ready)'}`;

/** The Speech-to-text box showing `current` (by default what it shows, else the stored
 * model); one the choices lack is shown as such once they have loaded. */
function showSttChoices(current = $('stt-model').value || (settings?.stt?.model ?? PARAKEET)) {
  const choices = custom?.stt ?? [];
  const options = choices.map((c) => option(c.id, sttLabel(c)));
  if (!choices.some((c) => c.id === current)) options.push(option(current, choices.length ? `${current} (not set up)` : current));
  $('stt-model').replaceChildren(...options);
  $('stt-model').value = current;
  showSttPrivacy();
}

/** Where the speech-to-text model chosen sends your commands, when it is an API. */
function showSttPrivacy() {
  const id = $('stt-model').value;
  const api = custom?.stt?.find((c) => c.id === id)?.api;
  const to = custom?.models?.find((m) => m.id === id)?.destination ?? 'its API';
  $('stt-privacy').textContent = api ? `Speech-to-text sends your recorded commands to ${to}.` : '';
}

/** The custom models and the speech-to-text choices, read again. */
async function loadCustomModels() {
  try {
    custom = await invoke('custom_models');
  } catch (e) {
    $('custom-models').replaceChildren(listItem(`Could not read them: ${e}`, 'muted'));
    return;
  }
  showSttChoices();
  showCustomModels();
}

/** A `custom-model-download` event's text (`{ id, done, total, stage }`). */
function customDownloadText(name, p) {
  switch (p.stage) {
    case 'downloading':
      return p.total ? `Downloading ${name}… ${mb(p.done)} of ${mb(p.total)} MB` : `Downloading ${name}… ${mb(p.done)} MB`;
    case 'checking': return `Checking ${name}'s download…`;
    case 'unpacking': return `Unpacking ${name}…`;
    default: return `${name} is in place: checking that it works…`;
  }
}

/** A `custom-model-download` event: how far the download is. */
function showCustomDownload(p) {
  if (typeof p?.id !== 'string' || typeof p.stage !== 'string') return;
  const name = custom?.models?.find((m) => m.id === p.id)?.name ?? savedModel(p.id)?.name ?? p.id;
  const bar = $('custom-progress');
  bar.hidden = false;
  bar.value = p.total ? Math.floor((p.done * 100) / p.total) : 0;
  $('custom-msg').className = 'hint';
  $('custom-msg').textContent = customDownloadText(name, p);
}

/** Downloads saved local model `model` from its URL; it is checked, then used once it passed. */
async function downloadCustomModel(model) {
  $('custom-msg').className = 'hint';
  $('custom-msg').textContent = `Downloading ${model.name}…`;
  try {
    await invoke('download_custom_model', { id: model.id });
    $('custom-msg').textContent = `${model.name} is downloaded; its check shows above.`;
  } catch (e) {
    $('custom-msg').className = 'hint error';
    $('custom-msg').textContent = `Download stopped: ${e}`;
  }
  $('custom-progress').hidden = true;
  await Promise.all([loadCustomModels(), loadVoices()]);
}

let refreshTimer = null;
/** Reloads Recent, the learned shortcuts (a line may be a newly learned one) and the custom
 * models (a line may be one's notice: a check passed or failed) a second after the last
 * service line. */
function scheduleRefresh() {
  clearTimeout(refreshTimer);
  refreshTimer = setTimeout(() => { loadRecent(); loadLearned(); loadCustomModels(); }, 1000);
}

/** The plain controls: id, the setting's path, and whether it is a checkbox. The wake word,
 * microphone, push-to-talk key, phrases and misheard words have their own code in
 * `showSettings`. */
const CONTROLS = [
  ['end-word', 'listening.endWord'],
  ['max-utterance', 'listening.maxUtteranceS'],
  ['follow-up', 'listening.followUpS'],
  ['barge-in', 'listening.bargeIn', true],
  ['save-wake-audio', 'privacy.saveWakeAudio', true],
  ['tones', 'feedback.tones', true],
  ['speech', 'feedback.speech', true],
  ['speech-rate', 'feedback.speechRate'],
  ['summarize-over', 'feedback.summarizeOverChars'],
  ['answer-dialogs', 'omp.answerDialogs', true],
  ['announce-questions', 'omp.announceQuestions'],
  ['done-sound', 'omp.doneSound', true],
  ['tern-enabled', 'tern.enabled', true],
  ['tern-confirm', 'tern.confirmRun', true],
  ['start-at-login', 'app.startAtLogin', true],
  ['interpreter-enabled', 'interpreter.enabled', true],
  ['interpreter-speak', 'interpreter.speak'],
  ['interpreter-learn', 'interpreter.learn', true],
  ['interpreter-memory', 'interpreter.memory', true],
  ['interpreter-commands', 'interpreter.commands', true],
  ['interpreter-model', 'interpreter.model'],
  ['interpreter-thinking', 'interpreter.thinking'],
  ['ptt-mode', 'hotkeys.pushToTalkMode'],
  ['stt-model', 'stt.model'],
];

/** The value at a settings path ("feedback.tones"). */
const valueAt = (s, path) => path.split('.').reduce((o, key) => o?.[key], s);
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

/** The two list editors' items in settings. */
const LIST_ITEMS = {
  phrases: (s) => s?.phrases ?? [],
  replacements: (s) => s?.stt?.replacements ?? [],
};

/** Settings saved without the form (a setting changed or edited by voice): kept, and shown in
 * the controls whose stored value changed, so unsaved edits elsewhere in the form stay. A list
 * changed by voice while its rows have unsaved edits keeps those rows, and Save is refused
 * until a reload (it would undo the voice change). */
function showSettings(next) {
  const before = settings;
  settings = next;
  for (const [id, path, checkbox] of CONTROLS) {
    const value = valueAt(next, path);
    if (value === undefined || same(valueAt(before, path), value)) continue;
    if (checkbox) $(id).checked = value;
    else $(id).value = String(value);
  }
  const wake = before?.wakeWords?.[0];
  const nextWake = next.wakeWords?.[0];
  if (!same(wake, nextWake)) {
    $('wake-phrase').value = nextWake?.phrase ?? '';
    $('sensitivity').value = String(nextWake?.sensitivity ?? 0.5);
    sensitivityMoved = false;
  }
  for (const [name, items] of Object.entries(LIST_ITEMS)) {
    const [was, now] = [items(before), items(next)];
    if (same(was, now)) continue;
    if (same(rowItems(name), was)) fillRows(name, now);
    else {
      staleNote = 'Changed by voice while you were editing this list: your rows are kept, but Save would undo the voice change. Copy what you need, then reload.';
      showStale(staleNote);
    }
  }
  const [wasQuick, nowQuick] = [before?.interpreter?.quickModels ?? [], next.interpreter?.quickModels ?? []];
  if (!same(wasQuick, nowQuick)) {
    if (same(quickItems(), wasQuick)) fillQuickRows(nowQuick);
    else {
      staleNote = 'Changed by voice while you were editing the quick models: your rows are kept, but Save would undo the voice change. Copy what you need, then reload.';
      showStale(staleNote);
    }
  }
  if (!same(before?.hotkeys?.pushToTalk ?? null, next.hotkeys?.pushToTalk ?? null)) {
    pttKey = next.hotkeys?.pushToTalk ?? null;
    showPttKey();
  }
  // The list may lack a newly chosen microphone: read it again.
  if (!same(before?.audio?.inputDevice, next.audio?.inputDevice)) loadMicrophones();
  // A voice picked by voice, the tray or a download: the list may have changed too.
  if (!same(before?.tts, next.tts)) loadVoices();
  // A model added or removed, or a speech-to-text model picked in the tray.
  if (!same(before?.models, next.models) || !same(before?.stt?.model, next.stt?.model)) loadCustomModels();
}

/** A setting's path, by its name in a voice change. */
const VOICE_SETTINGS = {
  announceQuestions: 'omp.announceQuestions',
  speakReplies: 'interpreter.speak',
  interpreter: 'interpreter.enabled',
  doneSound: 'omp.doneSound',
  tones: 'feedback.tones',
  confirmRun: 'tern.confirmRun',
  speechRate: 'feedback.speechRate',
};

/** A setting changed by voice (the app saves it). */
function showVoiceSetting(change) {
  const path = VOICE_SETTINGS[change?.name];
  if (!path) return;
  const [section, key] = path.split('.');
  showSettings({ ...settings, [section]: { ...settings[section], [key]: change.value } });
}

/** The heading each section starts with, by its name in "open settings at <section>". */
const SECTION_HEADINGS = {
  wakeWord: 'h-wake',
  microphone: 'h-audio',
  pushToTalk: 'h-ptt',
  omp: 'h-omp',
  interpreter: 'h-interpreter',
  models: 'h-models',
  phrases: 'h-phrases',
  tern: 'h-tern',
  app: 'h-app',
  recent: 'h-recent',
};

/** Scrolls the section named by voice into view (focus stays where it is); none: nothing. */
function showSection(section) {
  const id = SECTION_HEADINGS[section];
  if (id) $(id).scrollIntoView({ block: 'start' });
}

async function start() {
  $('form').addEventListener('submit', save);
  $('sensitivity').addEventListener('input', () => { sensitivityMoved = true; });
  $('ptt-set').addEventListener('click', startRecording);
  $('ptt-set').addEventListener('keydown', onPttKeydown);
  $('ptt-set').addEventListener('blur', cancelRecording);
  $('ptt-clear').addEventListener('click', clearPttKey);
  for (const [name, list] of Object.entries(LISTS)) $(list.add).addEventListener('click', () => addRow(name, '', '', true));
  $('learned-forget-all').addEventListener('click', () => forgetShortcuts(null));
  $('models-download').addEventListener('click', downloadModels);
  $('tts-download').addEventListener('click', downloadVoice);
  $('tts-preview').addEventListener('click', previewVoice);
  $('tts-model').addEventListener('change', () => {
    const m = speechModel($('tts-model').value);
    showVoices($('tts-model').value, '');
    $('tts-msg').className = 'hint';
    if (m?.api) {
      const to = custom?.models?.find((c) => c.id === m.id)?.destination ?? 'its API';
      $('tts-msg').textContent = `Voices send the text of replies to ${to}. Type a voice, or leave it empty for the one it was added with.`;
    } else if (m?.custom && !m.installed) {
      $('tts-msg').textContent = 'Not ready yet: it is checked in the background (see Models).';
    } else {
      $('tts-msg').textContent = m && !m.installed ? `Not on this PC yet: download it (${mb(m.bytes)} MB) and it is picked once it is in place.` : '';
    }
  });
  $('stt-model').addEventListener('change', showSttPrivacy);
  for (const id of ['am-source', 'am-slot']) $(id).addEventListener('change', showAddForm);
  $('am-base').addEventListener('input', showAddForm);
  $('am-name').addEventListener('input', () => {
    if (!idTyped) $('am-id').value = slugify($('am-name').value);
  });
  $('am-id').addEventListener('input', () => { idTyped = $('am-id').value.trim() !== ''; });
  $('am-lists').addEventListener('click', loadApiLists);
  $('am-add').addEventListener('click', addModel);
  showAddForm();
  $('quick-model-add').addEventListener('click', () => addQuickRow('', true));
  const loaded = await invoke('get_settings');
  settings = loaded.settings;
  if (loaded.error) {
    const banner = $('load-error');
    banner.textContent = `Your settings file could not be read (${loaded.error}). Save to replace it with the defaults shown here.`;
    banner.hidden = false;
  }
  fillForm();
  // Opened by voice "at <section>": the app says which as the page loads.
  showSection(window.__vdoSection);
  if (loaded.hotkeyError) pttMessage(loaded.hotkeyError, true);
  // Listen before asking for the state, so a change in between isn't missed; an event that
  // arrives first is newer than the `get_state` reply.
  let stateSeen = false;
  await listen('service-event', (event) => {
    const ev = event.payload;
    if (ev.kind === 'state') {
      stateSeen = true;
      showState(ev.state);
    } else if (ev.kind === 'setting') showVoiceSetting(ev.change);
    else if (ev.kind === 'settings') showSettings(ev.settings);
    else if (ev.kind === 'window' && ev.open) showSection(ev.section);
    else if (ev.kind === 'line') scheduleRefresh();
  });
  await listen('models-download', (event) => showDownload(event.payload));
  await listen('voice-download', (event) => showVoiceDownload(event.payload));
  await listen('custom-model-download', (event) => showCustomDownload(event.payload));
  const state = await invoke('get_state');
  if (!stateSeen) showState(state);
  await Promise.all([
    loadModels(), loadMicrophones(), loadOmp(), loadRecent(), loadLearned(), loadModelOptions(), loadVoices(), loadCustomModels(),
  ]);
}

start().catch((e) => {
  const el = $('status');
  el.textContent = `Error: ${e}`;
  el.className = 'status error';
});
