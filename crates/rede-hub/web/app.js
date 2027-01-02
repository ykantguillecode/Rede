// Sin frameworks. Nunca se inserta HTML: los nombres de archivo entran siempre como texto.
(function () {
  'use strict';
  var main = document.getElementById('main');
  var crumbs = document.getElementById('crumbs');
  var player = document.getElementById('player');
  var msg = document.getElementById('msg');
  var box = document.getElementById('q');
  var contents = document.getElementById('contents');
  var asked = 0; // la última búsqueda pedida: una respuesta vieja no pisa a una nueva
  var devices = [];
  var hubInfo = null;
  var files = Object.create(null); // equipo -> { carpeta: [ {path,size,mtime} ] }
  var MEDIA = /\.(mp4|m4v|mov|webm|mp3|m4a|aac|wav|ogg|oga|opus|flac|jpe?g|png|gif|webp)$/i;
  var SHOW_MAX = 200;
  var ES = document.documentElement.lang === 'es-ES';
  // El idioma lo pone el hub en la página: texto en inglés y en español.
  function tr(en, es) { return ES ? es : en; }

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined) e.textContent = text;
    return e;
  }
  function clear(node) { while (node.firstChild) node.removeChild(node.firstChild); }
  function enc(s) { return encodeURIComponent(s); }
  function say(text) { msg.textContent = text || ''; }

  function api(url) {
    return fetch(url, { credentials: 'same-origin' }).then(function (r) {
      if (r.status === 401) { location.href = '/login'; throw new Error('session'); }
      if (!r.ok) throw new Error(r.status === 503 ? tr('the hub is not ready', 'el hub no está listo') : 'error ' + r.status);
      return r.json();
    });
  }

  function size(n) {
    if (n < 1024) return n + ' B';
    var u = ['KB', 'MB', 'GB', 'TB'], i = -1;
    do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
    return n.toFixed(n < 10 ? 1 : 0) + ' ' + u[i];
  }
  function when(d) {
    if (d.state === 'silent') return tr('no recent contact', 'sin contacto reciente');
    if (d.state === 'old') return tr('online (old agent)', 'conectado (agente antiguo)');
    if (d.online) return tr('online', 'conectado');
    return d.last_seen ? tr('seen ', 'visto ') + new Date(d.last_seen * 1000).toLocaleString(ES ? 'es-ES' : 'en') : tr('no data', 'sin datos');
  }
  function span(s) { var m = Math.floor(s / 60); return Math.floor(m / 60) + ' h ' + (m % 60) + ' min'; }
  // Las cifras del monitor de un equipo; los textos del agente entran como texto, igual que todo.
  function figures(d) {
    var out = [], i = d.info, s = d.stats;
    if (i) out.push(i.version + ' · ' + i.os + ' ' + i.arch);
    if (d.latency_ms !== null) out.push(d.latency_ms + ' ms');
    if (s) {
      if (s.free_inbox !== null) out.push(size(s.free_inbox) + tr(' free in inbox', ' libres en la bandeja'));
      out.push(tr('running for ', 'en marcha ') + span(s.uptime));
      if (s.queued) out.push(s.queued + tr(' queued', ' en cola'));
    }
    return out.join(' · ');
  }
  // Para buscar: sin tildes ni mayúsculas, y NFC y NFD (macOS) quedan iguales.
  function fold(s) { return s.normalize('NFD').replace(/[\u0300-\u036f]/g, '').toLowerCase(); }
  // El enlace se hace con la ruta tal cual: el agente la busca byte a byte.
  function link(dev, share, path) {
    return '/dl/' + enc(dev) + '/' + enc(share) + '/' + path.split('/').map(enc).join('/');
  }
  function hash(parts) { return '#/' + parts.map(enc).join('/'); }

  function loadFiles(dev) {
    if (files[dev]) return Promise.resolve(files[dev]);
    return api('/api/files/' + enc(dev)).then(function (f) { files[dev] = f; return f; });
  }
  function loadDevices() {
    return api('/api/status').then(function (status) {
      var list = status.devices;
      hubInfo = status.hub;
      list.forEach(function (d) {
        var old = devices.filter(function (o) { return o.name === d.name; })[0];
        if (old && old.hash !== d.hash) delete files[d.name];
      });
      devices = list;
    });
  }

  function play(a, path) {
    clear(player);
    var type = /\.(mp4|m4v|mov|webm)$/i.test(path) ? 'video' : /\.(jpe?g|png|gif|webp)$/i.test(path) ? 'img' : 'audio';
    var m = document.createElement(type);
    if (type !== 'img') { m.controls = true; m.preload = 'metadata'; }
    m.src = a;
    player.appendChild(m);
    player.scrollIntoView();
  }

  function fileRow(dev, share, path, name, bytes) {
    var online = devices.filter(function (d) { return d.name === dev; })[0];
    var row = el('div', 'row' + (online && online.online ? '' : ' off'));
    var href = link(dev, share, path);
    row.appendChild(el('span', 'name', name));
    row.appendChild(el('span', 'meta', size(bytes)));
    if (MEDIA.test(path)) {
      var p = el('button', 'act', '▶');
      p.type = 'button';
      p.title = tr('Play', 'Reproducir');
      p.setAttribute('aria-label', p.title + ' ' + name);
      p.onclick = function () { play(href, path); };
      row.appendChild(p);
    }
    var a = el('a', 'act', '⬇');
    a.href = href;
    a.title = tr('Download', 'Descargar');
    a.setAttribute('aria-label', a.title + ' ' + name);
    row.appendChild(a);
    return row;
  }

  function crumbsFor(parts) {
    clear(crumbs);
    var all = [[tr('Devices', 'Equipos'), []]];
    for (var i = 0; i < parts.length; i++) all.push([parts[i], parts.slice(0, i + 1)]);
    all.forEach(function (c, i) {
      if (i) crumbs.appendChild(document.createTextNode(' / '));
      var a = el('a', '', c[0]);
      a.href = hash(c[1]);
      crumbs.appendChild(a);
    });
  }

  function viewDevices() {
    crumbsFor([]);
    clear(main);
    if (!devices.length) main.appendChild(el('p', '', tr('No devices yet. On the hub: rede invite', 'Aún no hay equipos. En el hub: rede invite')));
    if (hubInfo) {
      var free = hubInfo.free === null ? '' : ' · ' + size(hubInfo.free) + tr(' free', ' libres');
      main.appendChild(el('p', 'meta', 'Hub ' + hubInfo.version + ' · ' + tr('running for ', 'en marcha ') + span(hubInfo.uptime) + free + ' · ' + hubInfo.transfers + tr(' transfers', ' traslados')));
    }
    // El equipo que además es el hub va el primero, como uno solo.
    var central = devices.filter(function (d) { return d.on_hub; })[0];
    var ordered = central ? [central].concat(devices.filter(function (d) { return d !== central; })) : devices;
    var board = el('a', 'row');
    board.href = '#notes';
    board.appendChild(el('span', 'name', '📝 ' + tr('Text and links', 'Texto y enlaces')));
    main.appendChild(board);
    ordered.forEach(function (d) {
      var n = Object.keys(d.shares).reduce(function (t, k) { return t + d.shares[k]; }, 0);
      var row = el('a', 'row' + (d.online ? '' : ' off'));
      row.href = hash([d.name]);
      row.appendChild(el('span', 'dot'));
      row.appendChild(el('span', 'name', d.name + (d === central ? ' (hub)' : '')));
      row.appendChild(el('span', 'meta', n + tr(' files · ', ' archivos · ') + when(d)));
      main.appendChild(row);
    });
  }

  // Envío de archivos, de uno en uno. XHR y no fetch: es lo que dice cuánto se ha subido (Safari 14).
  var sending = false;
  function sendOne(dev, file) {
    return new Promise(function (done, fail) {
      var x = new XMLHttpRequest();
      x.open('POST', '/api/send/' + enc(dev) + '/' + enc(file.name));
      x.setRequestHeader('x-rede-send', '1');
      x.upload.onprogress = function (e) { say(tr('Sending ', 'Enviando ') + file.name + ': ' + size(e.loaded) + ' / ' + size(file.size)); };
      x.onload = function () {
        if (x.status === 401) location.href = '/login';
        if (x.status === 201) return done();
        fail(new Error(x.status === 507 ? tr('there is not enough room on that device', 'no cabe en ese equipo') : x.responseText || 'error ' + x.status));
      };
      x.onerror = function () { fail(new Error(tr('the file did not arrive', 'el archivo no ha llegado'))); };
      x.send(file);
    });
  }
  function sendBox(dev) {
    var row = el('div', 'row');
    var input = document.createElement('input');
    input.type = 'file';
    input.multiple = true;
    input.hidden = true;
    var button = el('button', 'act', tr('Send files…', 'Enviar archivos…'));
    button.type = 'button';
    button.disabled = sending;
    button.onclick = function () { input.click(); };
    input.onchange = function () {
      var list = Array.prototype.slice.call(input.files);
      var name = '';
      if (!list.length) return;
      sending = button.disabled = true;
      list.reduce(function (before, file) {
        return before.then(function () { name = file.name; return sendOne(dev, file); });
      }, Promise.resolve()).then(function () {
        say(tr('Files sent: ', 'Archivos enviados: ') + list.length);
      }, function (e) {
        say(name + ': ' + e.message);
      }).then(function () { sending = button.disabled = false; input.value = ''; });
    };
    row.appendChild(input);
    row.appendChild(button);
    return row;
  }

  // Solo sirve si el equipo tiene activado despertar por la red (casi siempre, por cable).
  function wakeRow(dev) {
    var row = el('div', 'row');
    var button = el('button', 'act', tr('Wake up', 'Despertar'));
    button.type = 'button';
    button.onclick = function () {
      button.disabled = true;
      fetch('/api/wake/' + enc(dev), { method: 'POST', credentials: 'same-origin', headers: { 'x-rede-send': '1' } }).then(function (r) {
        if (r.status === 401) location.href = '/login';
        say(r.ok ? tr('Wake-up signal sent. It may take a minute.', 'Señal enviada. Puede tardar un minuto.') : 'error ' + r.status);
      }, function () { say(tr('the hub does not answer', 'el hub no contesta')); }).then(function () { button.disabled = false; });
    };
    row.appendChild(button);
    return row;
  }

  function viewShares(dev) {
    var d = devices.filter(function (x) { return x.name === dev; })[0];
    crumbsFor([dev]);
    clear(main);
    if (!d) { main.appendChild(el('p', '', tr('That device does not exist.', 'Ese equipo no existe.'))); return; }
    var text = figures(d);
    if (text) main.appendChild(el('p', 'meta', text));
    if (d.history.length) {
      main.appendChild(el('p', 'meta', tr('Last 24 hours: ', 'Últimas 24 horas: ') + d.history.slice(-6).map(function (h) {
        return new Date(h[0] * 1000).toLocaleTimeString(ES ? 'es-ES' : 'en') + ' ' + (h[1] ? tr('online', 'conectado') : tr('offline', 'apagado'));
      }).join(', ')));
    }
    if (d.wake) main.appendChild(wakeRow(dev));
    if (d.inbox) main.appendChild(sendBox(dev));
    Object.keys(d.shares).sort().forEach(function (share) {
      var row = el('a', 'row' + (d.online ? '' : ' off'));
      row.href = hash([dev, share]);
      row.appendChild(el('span', 'name', share));
      row.appendChild(el('span', 'meta', d.shares[share] + tr(' files', ' archivos')));
      main.appendChild(row);
    });
  }

  // La carpeta que se está mirando, entera, en un .zip que monta el hub.
  function zipRow(dev, share, dir) {
    var row = el('div', 'row');
    var a = el('a', 'act', tr('Download folder (.zip)', 'Descargar carpeta (.zip)'));
    a.href = '/zip/' + [dev, share].concat(dir).map(enc).join('/');
    row.appendChild(a);
    return row;
  }

  var PHOTO = /\.(jpe?g|png|webp)$/i;
  var grid = false;
  var watcher = null;
  // La miniatura se pide cuando el cuadro está a la vista (Safari de Big Sur no tiene loading=lazy).
  function lazy(img) {
    if (!('IntersectionObserver' in window)) { img.src = img.getAttribute('data-src'); return; }
    if (!watcher) {
      watcher = new IntersectionObserver(function (seen) {
        seen.forEach(function (s) {
          if (!s.isIntersecting) return;
          watcher.unobserve(s.target);
          s.target.src = s.target.getAttribute('data-src');
        });
      }, { rootMargin: '200px' });
    }
    watcher.observe(img);
  }
  function tile(dev, share, x) {
    var path = x[1].path;
    var cell = el('div', 'tile');
    var button = el('button', 'shot');
    button.type = 'button';
    button.setAttribute('aria-label', x[0]);
    var img = document.createElement('img');
    img.alt = '';
    img.setAttribute('data-src', '/thumb/' + [dev, share].concat(path.split('/')).map(enc).join('/') + '?v=' + x[1].mtime);
    // Agente antiguo, HEIC o foto rota: queda el nombre.
    img.onerror = function () { img.parentNode && button.replaceChild(el('span', '', x[0]), img); };
    button.appendChild(img);
    button.onclick = function () { play(link(dev, share, path), path); };
    var a = el('a', 'get', '⬇');
    a.href = link(dev, share, path);
    a.setAttribute('aria-label', tr('Download', 'Descargar') + ' ' + x[0]);
    cell.appendChild(button);
    cell.appendChild(a);
    lazy(img);
    return cell;
  }

  function viewDir(dev, share, dir) {
    crumbsFor([dev, share].concat(dir));
    var prefix = dir.length ? dir.join('/') + '/' : '';
    return loadFiles(dev).then(function (f) {
      var folders = Object.create(null), list = [];
      (f[share] || []).forEach(function (e) {
        if (e.path.indexOf(prefix) !== 0) return;
        var rest = e.path.slice(prefix.length), i = rest.indexOf('/');
        if (i < 0) list.push([rest, e]); else folders[rest.slice(0, i)] = (folders[rest.slice(0, i)] || 0) + 1;
      });
      clear(main);
      if (list.length || Object.keys(folders).length) main.appendChild(zipRow(dev, share, dir));
      Object.keys(folders).sort().forEach(function (name) {
        var row = el('a', 'row');
        row.href = hash([dev, share].concat(dir, [name]));
        row.appendChild(el('span', 'name', '📁 ' + name));
        row.appendChild(el('span', 'meta', folders[name] + tr(' files', ' archivos')));
        main.appendChild(row);
      });
      list.sort(function (a, b) { return a[0] < b[0] ? -1 : 1; });
      var photos = list.filter(function (x) { return PHOTO.test(x[0]); });
      if (photos.length) {
        var bar = el('div', 'row');
        var change = el('button', 'act', grid ? tr('Show as list', 'Ver en lista') : tr('Show photos', 'Ver fotos'));
        change.type = 'button';
        change.onclick = function () { grid = !grid; route(); };
        bar.appendChild(change);
        main.appendChild(bar);
      }
      if (grid && photos.length) {
        var squares = el('div', 'grid');
        photos.forEach(function (x) { squares.appendChild(tile(dev, share, x)); });
        main.appendChild(squares);
        list = list.filter(function (x) { return !PHOTO.test(x[0]); });
      }
      list.forEach(function (x) {
        main.appendChild(fileRow(dev, share, x[1].path, x[0], x[1].size));
      });
      if (!main.firstChild) main.appendChild(el('p', '', tr('Empty folder.', 'Carpeta vacía.')));
    });
  }

  var folded = Object.create(null); // ruta -> ruta sin tildes, para no recalcularla en cada tecla
  function search(q) {
    crumbsFor([]);
    var needle = fold(q);
    return Promise.all(devices.map(function (d) { return loadFiles(d.name); })).then(function () {
      var hits = [], total = 0;
      devices.forEach(function (d) {
        var f = files[d.name] || {};
        Object.keys(f).forEach(function (share) {
          f[share].forEach(function (e) {
            var k = folded[e.path] || (folded[e.path] = fold(e.path));
            if (k.indexOf(needle) < 0) return;
            total++;
            if (hits.length < SHOW_MAX) hits.push([d.name, share, e]);
          });
        });
      });
      clear(main);
      hits.forEach(function (h) {
        var row = fileRow(h[0], h[1], h[2].path, h[2].path, h[2].size);
        row.insertBefore(el('span', 'meta', h[0] + ' · ' + h[1]), row.children[1]);
        main.appendChild(row);
      });
      if (total > hits.length) main.appendChild(el('p', '', tr('and ', 'y ') + (total - hits.length) + tr(' more: narrow your search', ' más: afina la búsqueda')));
      if (!total) main.appendChild(el('p', '', tr('Nothing found.', 'Nada encontrado.')));
    });
  }

  function searchContents(q) {
    crumbsFor([]);
    var mine = ++asked;
    return api('/api/search?q=' + enc(q)).then(function (found) {
      if (mine !== asked) return;
      clear(main);
      found.hits.forEach(function (h) {
        var row = fileRow(h.device, h.share, h.path, h.path, h.size);
        row.insertBefore(el('span', 'meta', h.device + ' · ' + h.share), row.children[1]);
        main.appendChild(row);
      });
      if (!found.hits.length) main.appendChild(el('p', '', tr('Nothing found.', 'Nada encontrado.')));
      if (found.skipped.length) main.appendChild(el('p', 'meta', tr('Not searched (off, old or not indexing): ', 'Sin mirar (apagados, antiguos o sin índice): ') + found.skipped.join(', ')));
    });
  }

  // Tablón del hub. Todo entra como texto; solo una dirección http(s) suelta se vuelve enlace.
  function noteWrite(url, method, body) {
    return fetch(url, { method: method, body: body, credentials: 'same-origin', headers: { 'x-rede-send': '1' } }).then(function (r) {
      if (r.status === 401) { location.href = '/login'; throw new Error('session'); }
      if (!r.ok) throw new Error(r.status === 413 ? tr('that text is too long', 'ese texto es demasiado largo') : 'error ' + r.status);
    });
  }
  function noteRow(note) {
    var row = el('div', 'row note');
    var trimmed = note.text.trim();
    var body;
    if (/^https?:\/\/\S+$/i.test(trimmed)) {
      body = el('a', 'name', trimmed);
      body.href = trimmed;
      body.target = '_blank';
      body.rel = 'noopener noreferrer';
    } else body = el('span', 'name', note.text);
    row.appendChild(body);
    var copy = el('button', 'act', tr('Copy', 'Copiar'));
    copy.type = 'button';
    copy.onclick = function () {
      navigator.clipboard.writeText(note.text).then(function () { say(tr('Copied.', 'Copiado.')); }, function () { say(tr('Could not copy.', 'No se ha podido copiar.')); });
    };
    row.appendChild(copy);
    var gone = el('button', 'act', '✕');
    gone.type = 'button';
    gone.title = tr('Delete', 'Borrar');
    gone.setAttribute('aria-label', gone.title);
    gone.onclick = function () {
      noteWrite('/api/notes/' + note.id, 'DELETE').then(route, function (e) { say(e.message); });
    };
    row.appendChild(gone);
    return row;
  }
  function viewNotes() {
    crumbsFor([]);
    return api('/api/notes').then(function (notes) {
      if (location.hash !== '#notes') return;
      clear(main);
      var area = document.createElement('textarea');
      area.rows = 3;
      area.setAttribute('aria-label', tr('Text or link', 'Texto o enlace'));
      var send = el('button', 'act', tr('Share', 'Compartir'));
      send.type = 'button';
      send.onclick = function () {
        if (!area.value.trim()) return;
        send.disabled = true;
        noteWrite('/api/notes', 'POST', area.value).then(route, function (e) { send.disabled = false; say(e.message); });
      };
      main.appendChild(area);
      main.appendChild(send);
      main.appendChild(el('p', 'meta', tr('Anyone signed in to this hub can see it. It is deleted after 24 hours.', 'Lo ve cualquiera con sesión en este hub. Se borra a las 24 horas.')));
      notes.forEach(function (n) { main.appendChild(noteRow(n)); });
    });
  }

  function route() {
    say('');
    var q = box.value.trim();
    var work;
    asked++;
    if (q.length >= 2 && contents.checked) work = searchContents(q);
    else if (q.length >= 2) work = search(q);
    else if (location.hash === '#notes') work = viewNotes();
    else {
      var p = location.hash.replace(/^#\/?/, '').split('/').filter(Boolean).map(decodeURIComponent);
      if (!p.length) work = Promise.resolve(viewDevices());
      else if (p.length === 1) work = Promise.resolve(viewShares(p[0]));
      else work = viewDir(p[0], p[1], p.slice(2));
    }
    work.catch(function (e) { if (e.message !== 'session') say(e.message); });
  }

  var timer;
  box.addEventListener('input', function () { clearTimeout(timer); timer = setTimeout(route, 200); });
  contents.addEventListener('change', route);
  window.addEventListener('hashchange', function () { box.value = ''; route(); });
  // Cada 30 s se refresca quién está conectado, sin tocar lo que se está mirando si hay búsqueda.
  setInterval(function () {
    loadDevices().then(function () { if (box.value.trim().length < 2 && !location.hash.replace('#', '').replace('/', '')) route(); }).catch(function () {});
  }, 30000);
  loadDevices().then(route).catch(function (e) { if (e.message !== 'session') say(e.message); });
})();
