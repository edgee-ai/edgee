// The Space owns the UI. Adapt its hosted instructions to this local session.
const metadata = JSON.parse(document.querySelector('script#edgee-local-metadata').textContent);
const version = document.querySelector('.version');
if (version) version.textContent = metadata.version ? 'v' + metadata.version : '';
const privacy = document.getElementById('privacy');
if (privacy) privacy.textContent = 'Processed on this machine. The playground does not store your messages or send them to a gateway.';
const local = document.getElementById('local');
if (local) {
  const status = document.createElement('span');
  status.id = 'local';
  status.className = 'outline';
  status.textContent = 'Local · ' + metadata.hardware;
  status.title = metadata.model + ' runs via the Edgee CLI. Press Ctrl+C in the terminal to stop.';
  local.replaceWith(status);
}
