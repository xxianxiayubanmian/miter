'use strict';

const container = document.getElementById('terminal');
const menu = document.getElementById('menu');
const backdrop = document.getElementById('wallpaper');
const page = document.documentElement;
const host = window.chrome.webview;
const send = (type, fields = {}) => window.ipc.postMessage(JSON.stringify({type, ...fields}));
const defaultFont = 'Miter Cascadia';
const fallback = `Consolas, "Microsoft YaHei UI", "Microsoft YaHei", "Segoe UI Emoji", monospace`;

let enabled = true;
let appliedFont = '';
let ready = false;
let fontChange = 0;
let fitFrame = 0;
let highlightFrame = 0;
let rules = [];
let markers = [];
let wallpaper = null;
let dimensions = '';

const terminal = new Terminal({
    allowProposedApi: true,
    allowTransparency: true,
    cursorBlink: true,
    cursorStyle: 'block',
    fontSize: 13,
    lineHeight: 1.25,
    letterSpacing: 0,
    linkHandler: {activate() {}},
    scrollOnUserInput: true,
});
const fit = new FitAddon.FitAddon();
const search = new SearchAddon.SearchAddon();
terminal.loadAddon(fit);
terminal.loadAddon(search);
terminal.loadAddon(new Unicode11Addon.Unicode11Addon());
terminal.unicode.activeVersion = '11';

function fontFamily(value) {
    const choice = value.trim();
    if (!choice || /^(monospace|cascadia code)$/i.test(choice)) {
        return `"${defaultFont}", ${fallback}`;
    }
    const families = choice.split(',').map(name => name.trim().replace(/^(['"])(.*)\1$/, '$2'))
        .filter(Boolean).map(name => `"${CSS.escape(name)}"`);
    return [...families, fallback].join(', ');
}

async function applyOptions(options) {
    const generation = ++fontChange;
    enabled = options.enabled;
    terminal.options.disableStdin = !enabled;
    terminal.options.cursorBlink = options.cursorBlink;
    terminal.options.cursorStyle = options.cursorStyle;
    terminal.options.scrollback = options.scrollback;
    terminal.options.theme = options.theme;
    page.classList.toggle('light', options.light);
    page.style.setProperty('--canvas', `rgb(${options.canvas.join(', ')})`);
    rules = options.highlights.map(({keyword, color}) => ({
        keyword: keyword.trim().toLowerCase(),
        color: /^#[a-f0-9]{6}$/i.test(color) ? color : options.light ? '#f8dfab' : '#634a1e',
    })).filter(rule => rule.keyword);
    const family = fontFamily(options.font);
    const fontKey = `${options.fontSize}:${family}`;
    if (fontKey !== appliedFont) {
        // Fit the grid only after the bundled face is ready. If an old
        // preference names a proportional face, use it for fallback glyphs
        // instead of letting it determine the width of the Latin cell grid.
        const bundled = `"${defaultFont}"`;
        await Promise.allSettled([400, 700].flatMap(weight => [family, bundled].map(name =>
            document.fonts.load(`${weight} ${options.fontSize}px ${name}`, '0'))));
        if (generation !== fontChange) return;
        const measure = document.createElement('canvas').getContext('2d');
        measure.font = `${options.fontSize}px ${family}`;
        const proportional = Math.abs(measure.measureText('W').width - measure.measureText('i').width) > 0.25;
        terminal.options.fontFamily = proportional ? `${bundled}, ${family}` : family;
        terminal.options.fontSize = options.fontSize;
        appliedFont = fontKey;
    }
    if (ready) {
        scheduleFit();
        scheduleHighlights();
    }
}

function fitTerminal() {
    fitFrame = 0;
    const size = fit.proposeDimensions();
    if (size && size.rows > 0 && size.cols > 1) fit.fit();
    if (!ready) return;
    const {rows, cols} = terminal;
    const next = `${rows}x${cols}`;
    if (next !== dimensions) {
        dimensions = next;
        send('resize', {rows, cols});
    }
    positionWallpaper();
}

function scheduleFit() {
    if (!fitFrame) fitFrame = requestAnimationFrame(fitTerminal);
}

function positionWallpaper() {
    if (!wallpaper) return;
    const width = document.body.clientWidth;
    if (!width || wallpaper.terminalWidth <= 0) return;
    const scale = width / wallpaper.terminalWidth;
    backdrop.style.width = `${wallpaper.width * scale}px`;
    backdrop.style.height = `${wallpaper.height * scale}px`;
    backdrop.style.left = `${-wallpaper.x * scale}px`;
    backdrop.style.top = `${-wallpaper.y * scale}px`;
}

function setWallpaper(next) {
    if (next) {
        if (!wallpaper || next.revision !== wallpaper.revision) {
            backdrop.style.backgroundImage = `url('/wallpaper.png?rev=${next.revision}')`;
        }
        backdrop.style.opacity = next.opacity;
    } else {
        backdrop.style.backgroundImage = '';
    }
    wallpaper = next;
    backdrop.hidden = !next;
    positionWallpaper();
}

function scheduleHighlights() {
    if (!highlightFrame && (rules.length || markers.length)) {
        highlightFrame = requestAnimationFrame(updateHighlights);
    }
}

function updateHighlights() {
    highlightFrame = 0;
    for (const marker of markers) marker.dispose();
    markers = [];
    const buffer = terminal.buffer.active;
    if (!rules.length || buffer.type !== 'normal') return;
    const cell = buffer.getNullCell();
    const cursorLine = buffer.baseY + buffer.cursorY;
    let remaining = 512;
    for (let y = 0; y < terminal.rows && remaining; y++) {
        const absolute = buffer.viewportY + y;
        const line = buffer.getLine(absolute);
        if (!line) continue;
        let text = '';
        const columns = [];
        const ends = [];
        for (let x = 0; x < terminal.cols; x++) {
            if (!line.getCell(x, cell) || !cell.getWidth()) continue;
            const chars = (cell.getChars() || ' ').toLowerCase();
            text += chars;
            for (let i = 0; i < chars.length; i++) {
                columns.push(x);
                ends.push(x + cell.getWidth());
            }
        }
        let marker;
        for (const {keyword, color} of rules) {
            for (let at = 0; remaining && (at = text.indexOf(keyword, at)) !== -1; at += keyword.length) {
                if (!marker) {
                    marker = terminal.registerMarker(absolute - cursorLine);
                    if (!marker) break;
                    markers.push(marker);
                }
                const x = columns[at];
                const width = ends[at + keyword.length - 1] - x;
                terminal.registerDecoration({marker, x, width, backgroundColor: color});
                remaining--;
            }
            if (!remaining) break;
        }
    }
}

function copySelection() {
    const text = terminal.getSelection();
    if (text) send('clipboard', {text});
}

function closeMenu() {
    menu.hidden = true;
}

const shortcuts = {
    f: 'find', k: 'new-connection', t: 'local-terminal', w: 'close-session',
    e: 'file-dock', pagedown: 'next-tab', pageup: 'previous-tab', v: 'paste',
};
terminal.attachCustomKeyEventHandler(event => {
    if (event.isComposing || event.type !== 'keydown' || event.altKey || event.metaKey) return true;
    const key = event.key.toLowerCase();
    if ((event.ctrlKey && key === 'c' && (event.shiftKey || terminal.hasSelection()))
        || (event.ctrlKey && key === 'insert')) {
        event.preventDefault();
        copySelection();
        return false;
    }
    const action = event.ctrlKey && (event.shiftKey || key.startsWith('page') || key === 'k')
        ? shortcuts[key] : event.shiftKey && key === 'insert' ? 'paste' : null;
    if (action) {
        event.preventDefault();
        send('shortcut', {action});
        return false;
    }
    return true;
});
terminal.onData(text => { if (enabled) send('data', {text}); });
terminal.onBinary(data => { if (enabled) send('binary', {data: btoa(data)}); });
terminal.onScroll(scheduleHighlights);
terminal.onResize(scheduleHighlights);
terminal.parser.registerOscHandler(7, uri => { send('directory', {uri}); return true; });
// Remote text may not write to the system clipboard.
terminal.parser.registerOscHandler(52, () => true);

function receive(message) {
    switch (message.type) {
        case 'settings': void applyOptions(message); break;
        case 'output': {
            const bytes = typeof Uint8Array.fromBase64 === 'function'
                ? Uint8Array.fromBase64(message.data)
                : Uint8Array.from(atob(message.data), char => char.charCodeAt(0));
            terminal.write(bytes, () => {
                send('drained');
                scheduleHighlights();
            });
            break;
        }
        case 'paste': if (enabled) terminal.paste(message.text); break;
        case 'copy': copySelection(); break;
        case 'focus': terminal.focus(); break;
        case 'search':
            if (message.backward === null) search.clearDecorations();
            if (message.text && message.backward === true) search.findPrevious(message.text);
            if (message.text && message.backward === false) search.findNext(message.text);
            break;
        case 'wallpaper': setWallpaper(message.wallpaper); break;
    }
}

container.addEventListener('contextmenu', event => {
    if (terminal.modes.mouseTrackingMode !== 'none' && !event.shiftKey) return;
    event.preventDefault();
    menu.querySelector('[data-action="copy"]').disabled = !terminal.hasSelection();
    menu.querySelector('[data-action="paste"]').disabled = !enabled;
    menu.hidden = false;
    menu.style.left = `${Math.max(0, Math.min(event.clientX, innerWidth - menu.offsetWidth - 2))}px`;
    menu.style.top = `${Math.max(0, Math.min(event.clientY, innerHeight - menu.offsetHeight - 2))}px`;
});
menu.addEventListener('mousedown', event => event.preventDefault());
menu.addEventListener('click', event => {
    const action = event.target.closest('button')?.dataset.action;
    closeMenu();
    if (action === 'copy') copySelection();
    else if (action === 'selectAll') terminal.selectAll();
    else if (action) send('shortcut', {action});
});
document.addEventListener('pointerdown', event => { if (!menu.contains(event.target)) closeMenu(); });
document.addEventListener('keydown', event => { if (event.key === 'Escape') closeMenu(); }, true);
window.addEventListener('blur', closeMenu);
for (const event of ['dragover', 'drop']) document.addEventListener(event, event => event.preventDefault());
// Paste crosses the native clipboard bridge so it can be validated and the
// terminal still supplies the correct bracketed-paste framing.
document.addEventListener('paste', event => {
    event.preventDefault();
    event.stopImmediatePropagation();
    if (enabled) send('shortcut', {action: 'paste'});
}, true);

async function start() {
    await applyOptions(window.miterTerminalOptions);
    terminal.open(container);
    fitTerminal();
    window.miterTerminal = Object.freeze({receive});
    host.addEventListener('message', event => receive(event.data));
    new ResizeObserver(scheduleFit).observe(container);
    window.addEventListener('resize', scheduleFit);
    document.addEventListener('visibilitychange', scheduleFit);
    dimensions = `${terminal.rows}x${terminal.cols}`;
    ready = true;
    send('ready', {rows: terminal.rows, cols: terminal.cols});
}

void start().catch(error => send('failed', {message: String(error).slice(0, 200)}));
