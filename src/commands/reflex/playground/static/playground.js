const $ = id => document.getElementById(id);
const examples = JSON.parse($('examples').textContent);
document.querySelector('.version').textContent = examples.version ? 'v' + examples.version : '';
const scenarios = {
  docs: {text: 'Fix the typo in the README title.'},
  database: {text: 'Design a zero-downtime migration from a single PostgreSQL primary to sharded storage. Preserve transaction ordering across shards and plan a rollback for partial failures.'},
  switch: {
    previous: 'Add CSV export to the invoices page.',
    reply: 'I added a Download CSV button and a streaming export endpoint.',
    text: "Forget CSV. Let's work on the login screen instead.",
  },
};
const turnButtons = document.querySelectorAll('[data-turn]');
const fields = ['text', 'previous', 'reply'];
const rows = document.querySelectorAll('tbody tr');
const title = $('headline').querySelector('span');
const emphasis = $('headline').querySelector('em');
const subtitle = $('subtitle').textContent;
const dialog = document.querySelector('dialog');
const code = dialog.querySelector('code');
const card = 'https://huggingface.co/edgee/reflex-code';
const tiers = ['low', 'medium', 'high', 'max'];
const percent = value => (value * 100).toFixed(2) + '%';
let comparing = true;
let active = 1;
let result = null;
let pending = null;

function resizeField(field) {
  field.style.height = 'auto';
  field.style.height = field.scrollHeight + 'px';
}
function fitConversation() {
  fields.forEach(id => resizeField($(id)));
}
new ResizeObserver(fitConversation).observe($('session').parentElement);
document.fonts.ready.then(fitConversation);

function showContext(show) {
  $('history').hidden = !show;
  $('context').setAttribute('aria-expanded', show);
  $('context').textContent = show ? '− Exclude context' : '+ Add previous exchange';
  fitConversation();
}

function setMode(compare) {
  comparing = compare;
  $('choices').hidden = $('columns').hidden = $('edit').hidden = !compare;
  $('context').hidden = $('composer').hidden = $('privacy').hidden = $('text').disabled = compare;
  document.querySelectorAll('.optional').forEach(el => el.hidden = compare);
  document.querySelector('table').classList.toggle('single', !compare);
  $('reply-title').textContent = compare ? 'Developer reply' : 'Developer message';
  if (!compare) {
    title.textContent = 'What does';
    emphasis.textContent = 'Reflex see?';
  }
  $('subtitle').textContent = compare ? subtitle :
    'Classify a coding task with Reflex Code. Add the previous exchange to see how the developer reacted to the agent.';
}

function selectTurn(index) {
  active = index;
  $('text').value = examples.turns[index].text;
  turnButtons.forEach(btn => btn.setAttribute('aria-pressed', Number(btn.dataset.turn) === index));
  result = examples.turns[index].result;
  render();
}

function count() {
  $('count').textContent = $('text').value.length + ' / 1200';
  $('run').firstChild.textContent = pending ? 'Classifying… ' : 'Classify ';
  $('run').querySelector('kbd').hidden = Boolean(pending);
  $('run').disabled = !$('text').value.trim() || Boolean(pending);
}

function invalidate() {
  pending?.abort();
  pending = null;
  result = null;
  $('error').textContent = '';
}

function openScenario(name) {
  invalidate();
  $('scenario').value = name;
  setMode(name === 'compare');
  const data = comparing ? examples : scenarios[name] || {};
  fields.forEach(id => $(id).value = data[id] || '');
  showContext(Boolean(data.previous || data.reply));
  if (comparing) {
    selectTurn(active);
  } else if (name === 'custom') {
    render();
    $('text').focus();
  } else {
    classify(false);
  }
}

// Editing a preset makes a live, single-turn session without modifying the original.
function edit() {
  if (comparing) setMode(false);
  $('scenario').value = 'custom';
  invalidate();
  render();
  fitConversation();
}
$('edit').onclick = () => {
  edit();
  $('text').focus();
};
$('context').onclick = () => {
  showContext($('history').hidden);
  edit();
  if (!$('history').hidden) $('previous').focus();
};
$('session').oninput = edit;
$('scenario').onchange = e => openScenario(e.target.value);
$('own').onclick = () => openScenario('custom');
$('toggle').onchange = decision;

// Keep the illustrative policy independent of the model and its default API route.
function policy(signals) {
  const tier = signals.capability.tier;
  const feedback = signals.reaction_context?.choice;
  const demanding = ['high', 'max'].includes(tier);
  const correction = feedback === 'correction';
  const strong = demanding || ($('toggle').checked && correction);
  return {tier, feedback, demanding, correction, strong};
}

function compareRoutes() {
  const [a,b] = examples.turns.map(turn => policy(turn.result.signals));
  title.textContent = a.tier === b.tier ? 'Same complexity.' : 'Different complexity.';
  emphasis.textContent = a.strong === b.strong ? 'Same route.' : 'Different route.';
  document.querySelectorAll('.choice small').forEach((el, i) => {
    const branch = i ? b : a;
    el.textContent = branch.feedback + ' → ' + (branch.strong ? 'Stronger' : 'Standard') + ' model';
  });
}

function decision() {
  if (comparing) compareRoutes();
  if (!result) {
    $('route').classList.remove('strong');
    $('route').textContent = pending ? 'Classifying…' : 'No route yet';
    $('reason').textContent = pending ? 'Waiting for model signals.' :
      'Classify the message to see which model your policy would select.';
    return;
  }
  const {tier, feedback, demanding, correction, strong} = policy(result.signals);
  $('route').classList.toggle('strong', strong);
  $('route').textContent = strong ? 'Use a stronger model' : 'Use the standard model';
  const prefix = comparing ? 'Reply ' + (active ? 'B' : 'A') + ' ' : 'The message ';
  if (demanding) {
    $('reason').textContent = prefix + 'has ' + tier + ' complexity. That alone triggers escalation, regardless of feedback.';
  } else if (correction) {
    $('reason').textContent = $('toggle').checked
      ? prefix + 'triggers escalation because it’s a correction. Complexity alone would keep the standard model.'
      : 'Correction detected. With escalation off, ' + tier + ' complexity keeps this on the standard model.';
  } else {
    $('reason').textContent = prefix + 'has ' + tier + ' complexity. ' +
      (feedback ? 'No correction was detected, so there’s no reason to escalate under this policy.' :
        'Without a previous exchange, only complexity affects the route.');
  }
}

function render() {
  const custom = $('scenario').value === 'custom';
  $('own').querySelector('span').textContent = custom ? 'Start over' : 'Try your own';
  $('timing').textContent = result ? (result.preset ? 'Precomputed' : 'Live · ' + result.ms + ' ms') +
    ' · ' + result.hardware : pending ? 'Classifying…' : '';
  $('json').disabled = $('probabilities').disabled = !result;
  $('session').setAttribute('aria-busy', Boolean(pending));
  const results = comparing ? examples.turns.map(turn => turn.result) : [result];
  const columns = results.map(item => {
    const s = item?.signals;
    return s ? [s.task_type.choice, s.capability.tier, s.reaction_context?.choice ?? 'No context'] : ['—', '—', '—'];
  });
  for (let i = 0; i < 2; i++) {
    const selected = comparing && active === i;
    $('columns').rows[0].cells[i+1].classList.toggle('active', selected);
    rows.forEach((row, j) => {
      const cell = row.cells[i+1];
      cell.hidden = !columns[i];
      cell.classList.toggle('active', selected);
      cell.textContent = columns[i]?.[j] ?? '';
    });
  }
  decision();
  count();
}

async function classify(scroll) {
  invalidate();
  const controller = new AbortController();
  pending = controller;
  render();
  const body = {text: $('text').value};
  if (!$('history').hidden) {
    for (const id of ['previous','reply']) {
      if ($(id).value.trim()) body[id] = $(id).value;
    }
  }
  const timeout = setTimeout(() => controller.abort(), 30000);
  try {
    const response = await fetch('/classify', {
      method:'POST', headers:{'Content-Type':'application/json'},
      body:JSON.stringify(body), signal:controller.signal,
    });
    const data = await response.json();
    if (pending !== controller) return;
    if (!response.ok) $('error').textContent = data.error || 'Unable to classify. Please retry.';
    else if (data?.signals?.task_type && data.signals.capability) result = data;
    else $('error').textContent = 'Unexpected response. Please retry.';
  } catch {
    if (pending !== controller) return;
    $('error').textContent = controller.signal.aborted ? 'Request timed out. Please retry.' :
      'Could not reach the classifier. Check your connection and try again.';
  } finally {
    clearTimeout(timeout);
    if (pending === controller) {
      pending = null;
      render();
      if (scroll && result && matchMedia('(max-width:900px)').matches) {
        document.querySelector('.results').scrollIntoView({block:'nearest'});
      }
    }
  }
}
$('run').onclick = () => {
  if (!comparing && !pending && $('text').value.trim()) classify(true);
};
$('session').onkeydown = event => {
  if (event.key === 'Enter' && (event.metaKey || event.ctrlKey) && !event.isComposing) {
    event.preventDefault();
    $('run').click();
  }
};
if (!/Mac|iPhone|iPad/.test(navigator.platform)) document.querySelector('kbd').textContent = 'Ctrl ↵';

function inspect(title, description, snippet, anchor, label) {
  $('dialog-title').textContent = title;
  $('description').textContent = description;
  $('distribution').replaceChildren();
  $('copied').textContent = '';
  code.textContent = snippet;
  code.parentElement.hidden = $('copy').hidden = !snippet;
  $('copy').querySelector('span').textContent = title.startsWith('JSON') ? 'Copy JSON' : 'Copy';
  $('docs').href = card + '#' + anchor;
  $('docs').textContent = label + ' ↗';
  dialog.showModal();
  dialog.scrollTop = code.parentElement.scrollTop = 0;
}
const suffix = () => comparing ? ' · Reply ' + (active ? 'B' : 'A') : '';
$('json').onclick = () => {
  inspect('JSON' + suffix(), 'Raw /classify result. The API route uses the default policy, with correction escalation on. For precomputed replies, ms measures inference at startup.',
    JSON.stringify(result, null, 2), 'read-the-outputs', 'Read the outputs');
};
$('probabilities').onclick = () => {
  const s = result.signals;
  inspect('Probabilities' + suffix(), 'The current message determines task type and complexity (weighted score ' +
    s.capability.score.toFixed(4) + '). Feedback also uses the previous exchange. These probabilities describe labels only.',
    '', 'read-the-outputs', 'How scores work');
  for (const [name, signal] of [['Task type',s.task_type], ['Complexity',s.capability], ['Feedback',s.reaction_context]]) {
    if (!signal) continue;
    const heading = document.createElement('h3');
    heading.textContent = name + ' · ' + (signal.choice ?? signal.tier);
    $('distribution').append(heading);
    const entries = Object.entries(signal.probabilities);
    if (signal.choice) entries.sort((a,b) => b[1] - a[1]);
    for (const [key,value] of entries) {
      const line = document.createElement('div');
      line.className = 'line';
      const bar = document.createElement('meter');
      bar.setAttribute('aria-hidden','true');
      bar.value = value;
      const label = document.createElement('span');
      label.textContent = signal.tier ? tiers[key] : key;
      line.append(label, bar, percent(value));
      $('distribution').append(line);
    }
  }
};
$('local').onclick = () => inspect('Running locally', examples.model + ' runs on your ' +
  examples.turns[0].result.hardware + ' via the Edgee CLI. Your messages stay on this machine. Press Ctrl+C in the terminal to stop the playground.',
  'edgee reflex playground', 'using-the-edgee-cli', 'Edgee CLI');
$('integrate').onclick = () => inspect('Route a request',
  'Run Reflex before your gateway call. Your application maps these signals to model IDs allowed by Edgee, LiteLLM or OpenRouter. This Python example mirrors your current switch setting.',
  'def choose(signals, standard, strong):\n' +
  '    escalate = ' + ($('toggle').checked ? 'True' : 'False') + '\n' +
  '    tier = signals["capability"]["tier"]\n' +
  '    feedback = signals.get("reaction_context", {})\n' +
  '    correction = feedback.get("choice") == "correction"\n' +
  '    if tier in ("high", "max") or (escalate and correction):\n' +
  '        return strong\n    return standard', 'route-a-request', 'Full gateway example');
$('dismiss').onclick = () => dialog.close();
$('copy').onclick = async () => {
  try {
    await navigator.clipboard.writeText(code.textContent);
    $('copied').textContent = 'Copied to clipboard.';
  } catch {
    const range = document.createRange();
    range.selectNodeContents(code);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    $('copied').textContent = 'Text selected. Use your device’s Copy command.';
  }
};

turnButtons.forEach(button => {
  const index = Number(button.dataset.turn);
  button.onclick = () => selectTurn(index);
  const span = button.querySelector('span');
  if (span) span.textContent = examples.turns[index].text;
});
openScenario('compare');
