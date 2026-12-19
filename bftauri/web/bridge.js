// Maps the IDE's desktop API (window.bfDesk) onto Tauri commands and events.
(() => {
  const T = window.__TAURI__;
  if (!T) return;
  const inv = T.core.invoke;
  const listen = T.event.listen;
  let openCb = null;
  const safe = (f) => (e) => { try { f(e); } catch (err) { console.error(err); inv('test_log', { msg: 'CBERR ' + err + ' ' + err.stack }); } };
  const deliver = (f) => { if (f && f.length && openCb) openCb(f); };
  const D = {
    versions: { shellName: 'Tauri', shellVersion: '', app: '' },
    open: () => inv('open_files'),
    save: (o) => inv('save_file', { path: o.path, code: o.code, enc: o.enc || '' }),
    saveAs: (o) => inv('save_as', { name: o.name, code: o.code, path: o.path || '', enc: o.enc || '' }),
    saveText: (o) => inv('save_text', { name: o.name, text: o.text }),
    showItem: (p) => inv('show_item', { path: p }),
    detect: (cc) => inv('detect', { pref: cc || '' }),
    browseCc: () => inv('browse_cc'),
    chooseExe: (o) => inv('choose_exe', { srcPath: o.srcPath || '', name: o.name || '', ask: !!o.ask }),
    compile: (o) => inv('compile', { code: o.code, backend: o.backend, emit: !!o.emit, out: o.out || null, cc: o.cc || '' }),
    run: (o) => inv('run_start', { exe: o.exe, input: o.input || [], closeStdin: !!o.closeStdin }),
    write: (id, t) => inv('run_write', { id, text: t }),
    eof: (id) => inv('run_eof', { id }),
    kill: (id) => inv('run_kill', { id }),
    console: (exe) => inv('run_console', { exe }),
    setLang: (lang) => inv('set_lang', { lang }),
    pathFor: () => '',
    ready: () => { inv('ready').then(deliver); },
    onData: (cb) => listen('run:data', safe((e) => cb({ id: e.payload.id, chunk: new Uint8Array(e.payload.chunk) }))),
    onExit: (cb) => listen('run:exit', safe((e) => cb(e.payload))),
    onMenu: (cb) => listen('menu', safe((e) => cb(e.payload))),
    onOpenFiles: (cb) => { openCb = cb; listen('open-files', (e) => deliver(e.payload)); },
  };
  window.bfDesk = D;
  inv('app_info').then((v) => { D.versions.app = v.version; D.versions.shellVersion = v.tauri; });
  listen('tauri://drag-drop', (e) => {
    const paths = (e.payload && e.payload.paths) || [];
    if (paths.length) inv('read_files', { paths }).then(deliver);
  });
})();
