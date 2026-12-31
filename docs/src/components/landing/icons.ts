// App icons shared by the landing page's components, emitted once as CSS
// custom properties instead of repeated inline styles on every icon element.
const files = import.meta.glob<string>(
  '../../../../crates/chasm-app-base/assets/icons/{claude,codex,agy,pi,opencode,status-ask,status-running,status-done,status-idle,branch,pr,checks-passing,chevron-down,search,terminal,split-right,split-down,maximise,x,plus,status-approval,copy,check,laptop,server,moon,globe}.svg',
  { query: '?url', import: 'default', eager: true },
);

const entries = Object.entries(files).map(([path, url]) => {
  const file = path.slice(path.lastIndexOf('/') + 1, -4);
  const name = file.startsWith('status-') ? file.slice(7) : file;
  return [name, url] as const;
});

export const agySrc = entries.find(([name]) => name === 'agy')![1];

export const iconStyles = entries
  .filter(([name]) => name !== 'agy')
  .map(([name, url]) => `.icon-${name}{--icon:url("${url}")}`)
  .join('');
