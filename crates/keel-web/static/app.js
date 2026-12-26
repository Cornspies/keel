// Progressive enhancement only: every page works without JavaScript.

document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy]");
  if (!button) return;
  const input = button.parentElement.querySelector("input");
  input.select();
  let copied = true;
  try {
    await navigator.clipboard.writeText(input.value);
  } catch {
    // Browsers have no clipboard for pages that don't come over https.
    copied = document.execCommand("copy");
  }
  button.dataset.label ??= button.textContent;
  button.textContent = copied ? "Copied" : "Not copied";
  setTimeout(() => (button.textContent = button.dataset.label), 1500);
});

// Close open dropdowns when clicking elsewhere.
document.addEventListener("click", (event) => {
  for (const open of document.querySelectorAll("details.dropdown[open]")) {
    if (!open.contains(event.target)) open.removeAttribute("open");
  }
});

// On Back the browser may show a page that it kept: not to somebody else
// than whom it was for, after signing out for example.
const viewer = document.body.dataset.viewer;
const checkViewer = () => {
  let last;
  try {
    last = localStorage.getItem("viewer");
  } catch {} // Then it's always loaded again.
  if (viewer === last) return;
  document.body.hidden = true;
  location.reload();
};
addEventListener("pageshow", (event) => event.persisted && checkViewer());
if (performance.getEntriesByType("navigation")[0]?.type === "back_forward") {
  checkViewer();
} else {
  try {
    localStorage.setItem("viewer", viewer);
  } catch {}
}

// Links in emails carry their token after "#", which browsers don't send to
// the server (so it stays out of request logs): move it into the form, and
// out of the address bar and history.
for (const input of document.querySelectorAll("input[data-fragment]")) {
  const value = new URLSearchParams(location.hash.slice(1)).get(input.dataset.fragment);
  if (value) {
    input.value = value;
    history.replaceState(null, "", location.pathname);
  }
  if (input.value) input.closest("[data-fragment-field]").hidden = true;
}

// "Copy raw file": the file's text to the clipboard. The button is hidden
// without JavaScript. The text is handed over as a promise where browsers
// allow it, so the click still counts as the reason for copying.
for (const button of document.querySelectorAll("[data-copy-raw]")) button.hidden = false;
document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy-raw]");
  if (!button) return;
  const text = fetch(button.dataset.copyRaw, { credentials: "same-origin" }).then((r) => {
    if (!r.ok) throw new Error(r.status);
    return r.text();
  });
  const icon = button.querySelector(".glyph");
  const show = (copied) => {
    button.title = copied ? "Copied" : "Couldn't copy the file";
    button.classList.toggle("copied", copied);
    icon.classList.toggle("glyph-check", copied);
    setTimeout(() => {
      button.title = "Copy raw file";
      button.classList.remove("copied");
      icon.classList.remove("glyph-check");
    }, 2000);
  };
  try {
    if (window.ClipboardItem && navigator.clipboard?.write) {
      const blob = text.then((t) => new Blob([t], { type: "text/plain" }));
      await navigator.clipboard.write([new ClipboardItem({ "text/plain": blob })]);
    } else {
      await navigator.clipboard.writeText(await text);
    }
    show(true);
  } catch {
    show(false);
  }
});

// The file tree beside a file: folders load their contents when opened.
// Without JavaScript they hold a link to the folder's page instead.
document.addEventListener("toggle", async (event) => {
  const folder = event.target;
  if (!(folder instanceof HTMLDetailsElement) || !folder.open || !folder.dataset.src || folder.dataset.loaded) return;
  folder.dataset.loaded = "1";
  const list = folder.querySelector(":scope > ul");
  try {
    const res = await fetch(folder.dataset.src, { credentials: "same-origin", headers: { Accept: "application/json" } });
    if (!res.ok) throw new Error(res.status);
    const { entries, more } = await res.json();
    const items = entries.map((e) => {
      const li = document.createElement("li");
      if (e.dir) {
        const details = Object.assign(document.createElement("details"), {});
        details.dataset.src = e.src;
        const summary = Object.assign(document.createElement("summary"), { className: "tree-dir", textContent: e.name });
        const inner = Object.assign(document.createElement("ul"), { className: "tree-list" });
        const fallback = Object.assign(document.createElement("a"), { className: "tree-more", href: e.url, textContent: "Open folder" });
        inner.append(Object.assign(document.createElement("li"), {}));
        inner.firstChild.append(fallback);
        details.append(summary, inner);
        li.append(details);
      } else {
        // (Submodules have no page.)
        const link = document.createElement(e.url ? "a" : "span");
        if (e.url) link.href = e.url;
        li.append(Object.assign(link, { className: "tree-file", textContent: e.name }));
      }
      return li;
    });
    if (more > 0) {
      const li = document.createElement("li");
      li.append(Object.assign(document.createElement("a"), { className: "tree-more", href: folder.querySelector(".tree-more")?.href ?? "#", textContent: `${more} more…` }));
      items.push(li);
    }
    list.replaceChildren(...items);
  } catch {
    delete folder.dataset.loaded;
  }
}, true);

// Watch and star buttons: send the form in the background and update the
// button and its count, instead of reloading the page. Without JavaScript
// (or if the request fails) the form posts and the page reloads as usual.
document.addEventListener("submit", async (event) => {
  const form = event.target.closest("form[data-toggle]");
  if (!form || form.dataset.busy) return;
  event.preventDefault();
  const button = form.querySelector("button");
  form.dataset.busy = "1";
  button.disabled = true;
  try {
    const res = await fetch(form.action, {
      method: "POST",
      body: new URLSearchParams(new FormData(form)),
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
    if (!res.ok) throw new Error(res.status);
    const { on, count } = await res.json();
    form.querySelector('input[name="to"]').value = on ? "off" : "on";
    for (const el of form.querySelectorAll("[data-on]")) el.textContent = on ? el.dataset.on : el.dataset.off;
    const title = on ? button.dataset.onTitle : button.dataset.offTitle;
    if (title) button.title = title;
    button.setAttribute("aria-pressed", String(on));
    if (button.dataset.onClass) button.classList.toggle(button.dataset.onClass, on);
    const counter = form.parentElement.querySelector("[data-count]");
    if (counter) {
      counter.textContent = count;
      counter.setAttribute("aria-label", `${counter.dataset.count}: ${count}`);
    }
  } catch {
    delete form.dataset.busy;
    form.submit();
    return;
  }
  button.disabled = false;
  delete form.dataset.busy;
});

// The contribution calendar starts at the latest weeks where it's too wide
// for the screen.
for (const box of document.querySelectorAll(".calendar-scroll")) box.scrollLeft = box.scrollWidth;

// Tab bars scroll sideways where they're too wide for the screen. Where the
// current tab is cut off, scroll the bar (not the page, which may have jumped
// to a #comment) to show it in the middle.
for (const tab of document.querySelectorAll(".tabs a.active")) {
  const bar = tab.parentElement;
  const past = tab.getBoundingClientRect().right - bar.getBoundingClientRect().right;
  if (past > 0) bar.scrollLeft += past + (bar.clientWidth - tab.offsetWidth) / 2;
}

document.addEventListener("focusin", (event) => {
  if (event.target.matches(".copy-field input")) event.target.select();
});

// Tree pages for large histories are sent before each file's last commit is
// known; fill those cells in once the server has worked them out.
const files = document.querySelector("table[data-last-commits]");
if (files) {
  files.classList.add("loading");
  fetch(files.dataset.lastCommits)
    .then((r) => (r.ok ? r.json() : {}))
    .catch(() => ({}))
    .then((commits) => {
      files.classList.remove("loading");
      for (const row of files.querySelectorAll("tr[data-name]")) {
        const c = commits[row.dataset.name];
        if (!c) continue;
        const link = Object.assign(document.createElement("a"), {
          href: c.url,
          className: "muted",
          textContent: c.summary,
        });
        const time = Object.assign(document.createElement("time"), {
          title: c.when_full,
          textContent: c.when,
        });
        row.querySelector(".msg").replaceChildren(link);
        row.querySelector(".when").replaceChildren(time);
      }
    });
}

// Inline review comments: open the comment form below a diff line in place
// instead of reloading the page (the link works without JavaScript too).
const inlineTemplate = document.getElementById("inline-form-template");
function lineForm(side, line, path) {
  const form = inlineTemplate.content.firstElementChild.cloneNode(true);
  form.dataset.for = `${side}:${line}:${path}`;
  for (const [name, value] of Object.entries({ side, line, path })) form.elements[name].value = value;
  return form;
}
function openLineForm(add) {
  const form = lineForm(add.dataset.side, add.dataset.line, add.closest("table").dataset.path);
  let row = add.closest("tr");
  // Below the line's existing threads, unless a form is already open.
  while (row.nextElementSibling?.classList.contains("thread-row")) {
    row = row.nextElementSibling;
    const open = row.querySelector(".inline-form");
    if (open?.dataset.for === form.dataset.for) return open;
  }
  if (add.dataset.side === "new" && !("cut" in add.dataset)) {
    // The line's text, without the "+" button.
    const code = add.closest("td").cloneNode(true);
    code.querySelector(".add-comment").remove();
    form.querySelector("[data-suggest]").dataset.text = code.textContent;
  }
  revealSuggest(form);
  const cell = Object.assign(document.createElement("td"), { colSpan: 3 });
  const tr = Object.assign(document.createElement("tr"), { className: "thread-row" });
  cell.append(form);
  tr.append(cell);
  row.after(tr);
  return form;
}
document.addEventListener("click", (event) => {
  const add = event.target.closest(".add-comment");
  if (add && inlineTemplate) {
    event.preventDefault();
    return openLineForm(add).elements.body.focus();
  }
  const cancel = event.target.closest(".inline-form button[data-cancel]");
  if (cancel) return (cancel.closest("tr") ?? cancel.closest("form")).remove();
  // "Suggest a change": start a suggestion block with the line's text.
  const suggest = event.target.closest("[data-suggest]");
  if (suggest) {
    const body = suggest.closest("form").elements.body;
    const block = "```suggestion\n" + suggest.dataset.text + "\n```\n";
    body.value = body.value ? `${body.value.trimEnd()}\n\n${block}` : block;
    body.focus();
    // Select the suggested line so it can be typed over.
    const start = body.value.lastIndexOf(block) + "```suggestion\n".length;
    body.setSelectionRange(start, start + suggest.dataset.text.length);
  }
});

// Suggestions need JavaScript, so their buttons start hidden.
function revealSuggest(root) {
  for (const b of root.querySelectorAll("[data-suggest]")) b.hidden = b.dataset.text === undefined;
}
revealSuggest(document);

// What somebody writes in a form outlives the page: they may send another
// form there first (to set a label, say), or look something up. The tab keeps
// it, and it's back when the form is shown again, until it was accepted or
// they cancel. The server sees none of this.
const tab = {
  get(key) {
    try {
      return JSON.parse(sessionStorage.getItem(key));
    } catch {
      return null;
    }
  },
  set(key, value) {
    try {
      sessionStorage.setItem(key, JSON.stringify(value));
    } catch {} // There's no room, or it isn't allowed.
  },
  drop(key) {
    try {
      sessionStorage.removeItem(key);
    } catch {}
  },
  drafts() {
    try {
      return Object.keys(sessionStorage).filter((key) => key.startsWith("draft "));
    } catch {
      return [];
    }
  },
};
// Some addresses take several forms, which `data-for` tells apart.
const draftKey = (form) => `draft ${form.getAttribute("action")} ${form.dataset.for ?? ""}`;
const isBox = (field) => field.type === "checkbox" || field.type === "radio";
const nameOf = (field) => (isBox(field) ? `${field.name}=${field.value}` : field.name);
// Never passwords. Hidden fields say what a text was when they began, for
// example, which goes with what they wrote.
const fieldsOf = (form) => [...form.elements].filter((f) => f.name && f.matches("textarea, select, input:not([type=password], [type=file])"));
const contentOf = (form) => Object.fromEntries(fieldsOf(form).map((f) => [nameOf(f), isBox(f) ? f.checked : f.value]));
function fill(form, content) {
  for (const field of fieldsOf(form)) {
    const value = content[nameOf(field)];
    if (value === undefined) continue;
    if (field.type === "checkbox") field.checked = value;
    else if (field.type === "radio") field.checked ||= value && !field.disabled;
    else if (!field.options || [...field.options].some((o) => o.value === value)) field.value = value;
  }
}
const textsOf = (form) => fieldsOf(form).filter((f) => !isBox(f) && !f.options && f.type !== "hidden");
const typedIn = (form) => textsOf(form).some((f) => f.value !== f.defaultValue);
// Those with room for a text, and on a board also those for its columns.
function textForms() {
  const fields = viewer ? document.querySelectorAll('form[method="post"] textarea, .board form input[name]:not([type])') : [];
  return [...new Set([...fields].map((f) => f.form))];
}
const cameBack = new Set(); // Refused, with what was typed.
const givenUp = new Set();
function keepDrafts() {
  const accepted = JSON.stringify(tab.get("accepted"));
  const before = new Set(tab.drafts());
  for (const form of textForms()) {
    const key = draftKey(form);
    const content = (typedIn(form) || cameBack.has(form)) && !givenUp.has(form) && contentOf(form);
    // (After going back, a form still says what was sent with it.)
    if (content && JSON.stringify([key, content]) !== accepted) tab.set(key, content);
    else if (before.has(key)) tab.drop(key);
  }
}
addEventListener("pagehide", keepDrafts);
document.addEventListener("visibilitychange", () => document.hidden && keepDrafts());
addEventListener("pageshow", (event) => event.persisted && givenUp.clear());
document.addEventListener("click", (event) => {
  const form = event.target.closest("[data-cancel]")?.closest("form");
  if (!form) return;
  givenUp.add(form);
  tab.drop(draftKey(form));
});
document.addEventListener("submit", (event) => {
  if (!event.defaultPrevented && event.target.getAttribute("method") === "post") tab.set("sent", draftKey(event.target));
});

function restoreDraft(form, say = true) {
  const draft = tab.get(draftKey(form));
  if (!draft || typedIn(form) || cameBack.has(form)) return;
  const before = contentOf(form);
  fill(form, draft);
  if (!typedIn(form)) return fill(form, before); // It says that already.
  const around = form.closest("details:not(.dropdown)");
  if (around) around.open = true;
  if (!say) return;
  const note = Object.assign(document.createElement("p"), { className: "restored", textContent: "Restored what you typed before. " });
  const discard = Object.assign(document.createElement("button"), { type: "button", className: "linkish", textContent: "Discard" });
  discard.addEventListener("click", () => {
    fill(form, before);
    note.remove();
  });
  note.append(discard);
  const field = form.querySelector("textarea") ?? form.elements[0];
  (field.closest("label") ?? field).before(note);
}

function restoreDrafts() {
  const last = tab.get("sent");
  tab.drop("sent");
  // Nobody finds what others wrote.
  if (last === "draft /logout " || (viewer && tab.get("viewer") !== viewer)) {
    for (const key of [...tab.drafts(), "accepted"]) tab.drop(key);
  }
  if (!viewer) return;
  tab.set("viewer", viewer);
  const draft = last && tab.get(last);
  if (draft) {
    // What's accepted leads on to another page. (A comment is saved too if
    // the issue couldn't be closed then: `data-saved`.)
    if (performance.getEntriesByType("navigation")[0]?.redirectCount > 0 || document.querySelector("[data-saved]")) {
      tab.set("accepted", [last, draft]);
      tab.drop(last);
    } else {
      // Most forms come back with it if it's refused, a comment on a line
      // maybe at another line. Otherwise it's kept for later.
      const same = (texts) => texts.some((t) => t.value) && texts.every((t) => t.value === draft[t.name]);
      const again = textForms().filter((f) => same(textsOf(f)));
      if (again.length) {
        cameBack.add(again.find((f) => draftKey(f) === last) ?? again[0]);
        tab.drop(last);
      } else if ([...document.querySelectorAll("textarea[readonly]")].some((t) => t.value && t.value === draft.body)) {
        // There's no form for it any more. The page has the text, to copy.
        tab.drop(last);
      }
    }
  }
  if (inlineTemplate) {
    const start = draftKey(inlineTemplate.content.firstElementChild);
    for (const key of tab.drafts()) {
      const at = key.startsWith(start) && /^(old|new):(\d+):(.+)$/s.exec(key.slice(start.length));
      if (!at) continue;
      const [, side, line, path] = at;
      const table = [...document.querySelectorAll("table[data-path]")].find((t) => t.dataset.path === path);
      const add = table?.querySelector(`.add-comment[data-side="${side}"][data-line="${line}"]`);
      if (add) {
        openLineForm(add);
      } else if (["head", "base"].some((name) => tab.get(key)?.[name] !== inlineTemplate.content.querySelector(`[name=${name}]`).value)) {
        // The line may have moved with new commits, or be the same in other
        // changes, for another base branch. The server finds it.
        const form = lineForm(side, line, path);
        form.prepend(Object.assign(document.createElement("p"), { className: "small", textContent: `Your comment on ${path}, line ${line}:` }));
        inlineTemplate.before(form);
      }
    }
  }
  for (const form of textForms()) restoreDraft(form);
}
restoreDrafts();

// Forms that are sent as soon as something is picked from a list. Not while
// somebody goes through it with the keyboard, which picks one after the
// other: they have the form's button.
for (const form of document.querySelectorAll("form[data-autosubmit]")) {
  let pointed = false;
  form.addEventListener("pointerdown", () => (pointed = true));
  form.addEventListener("keydown", () => (pointed = false));
  form.addEventListener("change", (event) => pointed && event.target.matches("select") && form.submit());
  // A branch of another repository doesn't exist in the new one.
  form.addEventListener("formdata", (event) => {
    for (const list of form.querySelectorAll("[data-resets]")) {
      if (!list.selectedOptions[0]?.defaultSelected) event.formData.delete(list.dataset.resets);
    }
  });
}

// More files than an upload can have aren't even sent: the server would hang
// up in the middle.
document.addEventListener("change", (event) => {
  const input = event.target;
  if (!input.matches("input[type=file][data-limits]")) return;
  const { limits, maxFiles, maxFile, maxTotal } = input.dataset;
  const sizes = [...input.files].map((file) => file.size);
  const tooMuch = sizes.length > maxFiles || sizes.some((size) => size > maxFile) || sizes.reduce((sum, size) => sum + size, 0) > maxTotal;
  input.setCustomValidity(tooMuch ? limits : "");
  input.reportValidity();
});

// Reactions: toggle without leaving the spot on the page. The server
// answers with the updated page; only the reactions are swapped in.
document.addEventListener("submit", (event) => {
  const form = event.target.closest(".reaction-form");
  if (!form || !event.submitter) return;
  event.preventDefault();
  const body = new URLSearchParams(new FormData(form, event.submitter));
  form.closest("details.dropdown[open]")?.removeAttribute("open");
  form.querySelector("details[open]")?.removeAttribute("open");
  fetch(form.action, { method: "POST", body })
    .then((r) => (r.ok ? r.text() : Promise.reject()))
    .then((html) => {
      const page = new DOMParser().parseFromString(html, "text/html");
      const fresh = page.getElementById(form.dataset.reactions);
      if (fresh) document.getElementById(form.dataset.reactions)?.replaceWith(fresh);
      else location.reload();
    })
    .catch(() => {
      // Without the clicked button, a plain submit wouldn't say which reaction.
      const { name, value } = event.submitter;
      form.append(Object.assign(document.createElement("input"), { type: "hidden", name, value }));
      form.submit();
    });
});

// Long conversations are shown in parts. The server doesn't see which
// comment a link is to: if this page doesn't show it, get the part it's in.
const linked = /^#comment-(\d+)$/.exec(location.hash);
const asked = new URLSearchParams(location.search);
if (linked && asked.get("at") !== linked[1]) {
  const comment = document.getElementById(linked[0].slice(1));
  if (comment ? comment.querySelector("[data-left-out]") : document.querySelector("[data-gap]")) {
    // The page can be about one file.
    asked.set("at", linked[1]);
    location.replace(`?${asked}${linked[0]}`);
  }
}

// Links to a heading in a text, as on GitHub (`#install`). There its id has a
// prefix, so that no text can take the ids of the page.
const showHeading = () => {
  let place;
  try {
    place = decodeURIComponent(location.hash.slice(1));
  } catch {} // It's no such link.
  if (!place || document.getElementById(place)) return;
  const find = (id) => document.getElementById(id) ?? document.getElementsByName(id)[0];
  (find(`user-content-${place}`) ?? find(`user-content-${place.toLowerCase()}`))?.scrollIntoView();
};
addEventListener("hashchange", showHeading);
showHeading();

// Pages that show work in progress (like an import) reload until it's done,
// unless somebody is using them just then, or doesn't see them.
const refresh = document.querySelector("[data-refresh]");
if (refresh) {
  const inUse = () =>
    document.hidden ||
    document.activeElement?.matches("input, select, textarea") ||
    document.querySelector("details.dropdown[open]") ||
    [...document.querySelectorAll("input, textarea")].some((field) => field.value !== field.defaultValue);
  setInterval(() => inUse() || location.reload(), Number(refresh.dataset.refresh) * 1000);
}

// The theme switch takes effect at once instead of reloading the page.
document.addEventListener("submit", (event) => {
  const form = event.target.closest(".theme-switch");
  if (!form || !event.submitter) return;
  event.preventDefault();
  const theme = event.submitter.value;
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  for (const b of form.querySelectorAll("button")) b.setAttribute("aria-pressed", String(b === event.submitter));
  fetch(form.action, { method: "POST", body: new URLSearchParams({ theme, js: "1" }) }).catch(() => {});
});

// Project boards: drag cards within and between columns. Each card's menu
// does the same without scripts.
const board = document.querySelector(".board[data-board]");
if (board) {
  const url = board.dataset.board;
  let dragged = null; // The card, where it was, and whether it was dropped.
  let moves = Promise.resolve(); // They're sent one after the other.
  let waiting = 0;
  let outdated = false;
  const ok = (answer) => (answer.ok ? answer : Promise.reject(answer.status));
  const failed = () => location.assign(url);
  // Counts and menus as the server sees them now. That waits for a card
  // that's being dragged, for other moves, and while somebody is typing.
  const refresh = async () => {
    outdated = true;
    const html = await fetch(url).then(ok).then((r) => r.text());
    const typing = board.contains(document.activeElement) && document.activeElement.matches("textarea, input");
    if (dragged || waiting || typing) return;
    outdated = false;
    const fresh = new DOMParser().parseFromString(html, "text/html").querySelector(".board[data-board]");
    if (!fresh) return;
    keepDrafts();
    board.replaceChildren(...fresh.childNodes);
    for (const form of textForms()) restoreDraft(form, false);
  };
  const move = (card, column, position) => {
    for (const c of board.querySelectorAll("[data-column]")) c.querySelector(".count").textContent = c.querySelectorAll(".board-card").length;
    waiting += 1;
    const body = new URLSearchParams({ column, position, js: "1" });
    moves = moves
      .then(() => fetch(`${url}/cards/${card}/move`, { method: "POST", body }))
      .finally(() => (waiting -= 1))
      .then(ok)
      .then(() => waiting || refresh())
      .catch(failed);
  };
  board.addEventListener("dragstart", (event) => {
    const card = event.target.closest?.(".board-card[draggable]");
    if (!card) return;
    dragged = { card, list: card.parentElement, next: card.nextElementSibling, dropped: false };
    event.dataTransfer.effectAllowed = "move";
    event.dataTransfer.setData("text/plain", card.dataset.card);
    card.classList.add("dragging");
  });
  board.addEventListener("dragover", (event) => {
    if (!dragged) return;
    event.preventDefault();
    // Between the columns it stays where it is.
    const list = event.target.closest("[data-column]")?.querySelector(".board-cards");
    if (!list) return;
    const before = [...list.children].find((c) => {
      const box = c.getBoundingClientRect();
      return c !== dragged.card && event.clientY < box.top + box.height / 2;
    });
    if (before) list.insertBefore(dragged.card, before);
    else list.append(dragged.card);
  });
  board.addEventListener("drop", (event) => {
    if (!dragged) return;
    event.preventDefault();
    dragged.dropped = true;
  });
  board.addEventListener("dragend", () => {
    if (!dragged) return;
    const { card, list, next, dropped } = dragged;
    dragged = null;
    card.classList.remove("dragging");
    // Given up, with Escape or outside the board.
    if (!dropped) list.insertBefore(card, next);
    if (card.parentElement !== list || card.nextElementSibling !== next) {
      const position = [...card.parentElement.children].indexOf(card);
      move(card.dataset.card, card.closest("[data-column]").dataset.column, position);
    } else if (outdated) {
      refresh().catch(failed);
    }
  });
  board.addEventListener("focusout", () => outdated && !waiting && refresh().catch(failed));
}

// Menus open where they can be seen: lifted out of a box that would cut them
// off (a project board, which scrolls sideways), and nudged back inside the
// screen when they would stick out of it (a button near an edge, or a toolbar
// or sidebar that wrapped on a narrow screen).
function clippedBy(details, menu) {
  const r = menu.getBoundingClientRect();
  for (let box = details.parentElement; box && box !== document.body; box = box.parentElement) {
    const style = getComputedStyle(box);
    if (style.overflowX === "visible" && style.overflowY === "visible") continue;
    const b = box.getBoundingClientRect();
    if (r.left < b.left || r.right > b.right || r.top < b.top || r.bottom > b.bottom) return true;
  }
  return false;
}

const lifted = new WeakMap(); // Where such a menu is, seen from its button.
const buttonOf = (menu) => menu.parentElement.querySelector(":scope > summary").getBoundingClientRect();
function follow(menu) {
  const button = buttonOf(menu);
  const { top, left } = lifted.get(menu);
  menu.style.top = `${button.top + top}px`;
  menu.style.left = `${button.left + left}px`;
}
function placeMenu(details) {
  const menu = details instanceof HTMLDetailsElement && details.matches(".dropdown") && details.querySelector(":scope > .dropdown-menu");
  if (!menu) return;
  menu.classList.remove("menu-lifted");
  for (const p of ["top", "left", "translate"]) menu.style.removeProperty(p);
  if (!details.open) return;
  if (clippedBy(details, menu)) {
    menu.classList.add("menu-lifted");
    const button = buttonOf(menu);
    const { width, height } = menu.getBoundingClientRect();
    // Below its button if there's room, else above it, else over it.
    let top = button.height + 4;
    if (button.top + top + height > innerHeight - 8) {
      top = button.top - height - 4 > 8 ? -height - 4 : Math.max(8, innerHeight - height - 8) - button.top;
    }
    lifted.set(menu, { top, left: details.matches(".dropdown-right") ? button.width - width : 0 });
    follow(menu);
  }
  const { left, right } = menu.getBoundingClientRect();
  const width = document.documentElement.clientWidth;
  const shift = left < 8 ? 8 - left : right > width - 8 ? width - 8 - right : 0;
  if (shift) menu.style.translate = `${shift}px`;
}
document.addEventListener("toggle", (event) => placeMenu(event.target), true);
// The page comes with a menu open if what it's for was refused.
for (const details of document.querySelectorAll(".dropdown[open]")) {
  placeMenu(details);
  details.scrollIntoView({ block: "center" });
  placeMenu(details);
}
// Lifted menus don't scroll along by themselves.
addEventListener("scroll", () => document.querySelectorAll(".menu-lifted").forEach(follow), { capture: true, passive: true });

// A second click on a button whose form is on its way doesn't send it again
// (the browser would drop the first request, and show the answer to the
// second: "already merged", say). It can be sent again after a while, in
// case it was stopped. This comes last, after the scripts that send forms
// themselves.
const sent = new WeakMap();
document.addEventListener("submit", (event) => {
  if (event.defaultPrevented || event.target.getAttribute("method") !== "post") return;
  if (event.timeStamp - (sent.get(event.target) ?? -Infinity) < 5000) event.preventDefault();
  else sent.set(event.target, event.timeStamp);
});
addEventListener("pageshow", (event) => {
  // Back on a page that was left with a form.
  if (event.persisted) for (const form of document.forms) sent.delete(form);
});
