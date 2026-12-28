// The Space owns the UI. Adapt its hosted instructions to this local session.
const examples = JSON.parse(document.getElementById('examples').textContent);
const version = document.querySelector('.version');
if (version) version.textContent = examples.version ? 'v' + examples.version : '';
const privacy = document.getElementById('privacy');
if (privacy) privacy.textContent = 'Processed on this machine. The playground does not store your messages or send them to a gateway.';
const local = document.getElementById('local');
if (local) {
  const hardware = examples.turns[0].result.hardware;
  const status = document.createElement('span');
  status.id = 'local';
  status.className = 'outline';
  status.textContent = 'Local · ' + hardware;
  status.title = examples.model + ' runs via the Edgee CLI. Press Ctrl+C in the terminal to stop.';
  local.replaceWith(status);
}
