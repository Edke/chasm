// Writes replies as the app does, where the prototype adds a few characters at
// a time: whole words come out at an even pace and fade in, and what grows at
// the end glides into view. The figures are those of chasm-app-chat's
// reveal.rs and glide.rs, in seconds.
const LAG = 0.15;
const FLUSH_LAG = 0.06;
const MIN_RATE = 90;
const RATE_EASE = 0.06;
const FADE = 0.3;
const GLIDE = 0.14;
/** Characters a second that arrive on top of the prototype's own 90 or so. */
const ARRIVE = 70;

/** The reply each session is writing. */
const reveals = new Map();

const plainMd = md;
md = (source) => {
  for (const { message, visible } of reveals.values()) if (message.md === source) return plainMd(source.slice(0, visible));
  return plainMd(source);
};
// A turn ends once its last words have faded in, or goes on with `then`.
const plainFinish = finishTurn;
finishTurn = (session, shown) => {
  const reveal = reveals.get(session);
  if (reveal && (reveal.visible < reveal.message.md.length || reveal.marks.length)) return;
  reveals.delete(session);
  const { then } = session;
  if (!then) {
    const reply = shown && $('stream');
    if (reply) glide.reply = reply.getBoundingClientRect().top;
    return plainFinish(session, shown);
  }
  session.then = null;
  then();
};

/** Where the text shown ends with `at` characters let out, in whole words. */
function wordEnd(text, at, ended) {
  if (at >= text.length) at = text.length;
  if (at === text.length && ended) return at;
  if (!at || /\s/.test(text[at - 1])) return at;
  const rest = text.slice(at).search(/\s/);
  if (rest >= 0) return at + rest;
  return ended ? text.length : text.slice(0, at).search(/\S*$/);
}

function letOut(reveal, ended, now, dt) {
  const text = reveal.message.md;
  const backlog = text.length - reveal.pos;
  const want = backlog > 0 ? Math.max(backlog / (ended ? FLUSH_LAG : LAG), MIN_RATE) : 0;
  reveal.rate += (want - reveal.rate) * (1 - Math.exp(-dt / RATE_EASE));
  if (backlog > 0) reveal.pos = Math.min(text.length, reveal.pos + Math.max(reveal.rate, MIN_RATE) * dt);
  const end = wordEnd(text, Math.floor(reveal.pos), ended);
  if (end > reveal.visible) {
    if (text.slice(reveal.visible, end).trim()) reveal.marks.push({ from: reveal.drawn, at: now });
    reveal.visible = end;
  }
  reveal.marks = reveal.marks.filter(({ at }) => now - at < FADE);
}

/** Draws the reply in `box`, its newest words as opaque as they are by now. */
function drawReply(box, reveal, now) {
  // A render puts an empty box in place of the last one.
  if (box === reveal.box && reveal.visible === reveal.lastVisible && !reveal.marks.length && !reveal.lastMarks) return;
  reveal.box = box;
  reveal.lastVisible = reveal.visible;
  reveal.lastMarks = reveal.marks.length;
  box.innerHTML = md(reveal.message.md);
  const texts = [];
  const walker = document.createTreeWalker(box, NodeFilter.SHOW_TEXT);
  let drawn = 0;
  while (walker.nextNode()) {
    const node = walker.currentNode;
    if (node.parentElement.closest('button, .lang')) continue;
    texts.push([node, drawn]);
    drawn += node.length;
  }
  reveal.drawn = drawn;
  reveal.marks.forEach(({ from, at }, i) => {
    const to = reveal.marks[i + 1]?.from ?? drawn;
    const opacity = 1 - (1 - (now - at) / FADE) ** 3;
    for (const [node, start] of texts) {
      const first = Math.max(from, start);
      const last = Math.min(to, start + node.length);
      if (first >= last) continue;
      const range = document.createRange();
      range.setStart(node, first - start);
      range.setEnd(node, last - start);
      reveal.spans.push([range, opacity]);
    }
  });
  // From the end, so that the ranges before stay where they are.
  for (const [range, opacity] of reveal.spans.splice(0).reverse()) {
    const span = document.createElement('span');
    span.style.opacity = opacity;
    range.surroundContents(span);
  }
}

// A turn that ends stays open: folding its work away would be a jump.
const plainFold = foldHtml;
foldHtml = (session, turn, messages, open) => (open ? '' : plainFold(session, turn, messages, open));
for (const session of SESSIONS) if (busy(session)) S.open[`fold:${session.id}:${turnsOf(session).length - 1}`] = true;

/** `reply` is where the reply of a turn that has just ended was. */
const glide = {
  from: 0,
  at: -1,
  height: 0,
  view: '',
  reply: null,
  col: null,
  padBottom: 0,
  scrollHeight: -1,
  offsetHeight: -1,
  lastChild: null,
};
/** Follows the end of the chat, and lets what grew there glide in. */
function follow(now) {
  const chat = $('conv');
  const column = chat?.querySelector('.col');
  if (!column?.firstElementChild) return;
  const view = `${S.mainId} ${chat.clientWidth} ${chat.clientHeight}`;
  const gliding = glide.from !== 0 && now - glide.at < GLIDE;
  const scrollHeight = chat.scrollHeight;
  const offsetHeight = column.offsetHeight;
  const lastChild = column.lastElementChild;
  if (
    !gliding &&
    glide.from === 0 &&
    glide.reply === null &&
    view === glide.view &&
    scrollHeight === glide.scrollHeight &&
    offsetHeight === glide.offsetHeight &&
    lastChild === glide.lastChild
  ) {
    return;
  }
  const status = column.querySelector(':scope > .live');
  column.style.translate = '';
  if (status) status.style.translate = '';
  const offset = () => glide.from * Math.max(0, 1 - (now - glide.at) / GLIDE) ** 3;
  const height = lastChild.getBoundingClientRect().bottom - column.firstElementChild.getBoundingClientRect().top;
  const grown = height - glide.height;
  if (view !== glide.view || grown < -0.5 || grown > chat.clientHeight * 0.8) glide.from = 0;
  else if (grown > 0.5) Object.assign(glide, { from: offset() + grown, at: now });
  chat.scrollTop = chat.scrollHeight;
  const ended = glide.reply !== null && column.querySelector(':scope > .latest .asst');
  if (ended) Object.assign(glide, { from: glide.reply - ended.getBoundingClientRect().top, at: now });
  if (glide.col !== column) {
    glide.col = column;
    glide.padBottom = parseFloat(getComputedStyle(column).paddingBottom);
  }
  const by = offset();
  if (by === 0) glide.from = 0;
  Object.assign(glide, { height, view, reply: null, scrollHeight: chat.scrollHeight, offsetHeight: column.offsetHeight, lastChild });
  // Scrolling lands on whole pixels, and the chat's height doesn't.
  const foot = chat.getBoundingClientRect().bottom - glide.padBottom;
  const off = foot - lastChild.getBoundingClientRect().bottom;
  column.style.translate = `0 ${by + (Math.abs(off) < 2 ? off : 0)}px`;
  // The status line stays at the foot, and the text rises from behind it.
  if (status) status.style.translate = `0 ${-by}px`;
}

let drawnAt = 0;
requestAnimationFrame(function frame() {
  const now = clock.now / 1000;
  for (const session of SESSIONS) {
    const message = lastMsg(session);
    if (session.pending && !session.steps?.length && message.md !== undefined && !reveals.has(session))
      reveals.set(session, { message, pos: 0, visible: 0, rate: 0, drawn: 0, due: 0, marks: [], spans: [] });
    const reveal = reveals.get(session);
    if (!reveal) continue;
    // The last character is left to the prototype, which ends the turn.
    reveal.due += ARRIVE * (now - drawnAt);
    const more = Math.max(0, Math.min(Math.floor(reveal.due), session.pending.length - 1));
    reveal.due -= Math.floor(reveal.due);
    message.md += session.pending.slice(0, more);
    session.pending = session.pending.slice(more);
    letOut(reveal, !session.pending, now, now - drawnAt);
    if (session === current() && $('stream')) drawReply($('stream'), reveal, now);
  }
  follow(now);
  drawnAt = now;
  requestAnimationFrame(frame);
});
