/*
 * Copyright 2026 Philip Bonev
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://apache.org
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import { t, applyStatic } from "/i18n.js";
import { initAppearance } from "/appearance.js";

const { invoke, convertFileSrc } = window.__TAURI__.core;
const { emit } = window.__TAURI__.event;
const { getCurrentWindow } = window.__TAURI__.window;

applyStatic();

const win = getCurrentWindow();
win.setTitle(t("view.window")).catch(() => {});

const titleEl = document.querySelector("#v-title");
const pre = document.querySelector("#v-pre");
const hint = document.querySelector("#v-hint");
const wrapCheckbox = document.querySelector("#v-wrap");
const wrapOption = wrapCheckbox.closest("label");
const imageContainer = document.querySelector("#v-image-container");
const image = document.querySelector("#v-image");
const measureCanvas = document.createElement("canvas");
const measureContext = measureCanvas.getContext("2d");

initAppearance(() => {
  if (viewState && viewState.syntaxExtension !== null) highlightCodeText(viewState);
  else renderViewerText();
}).catch(() => {});

wrapCheckbox.addEventListener("change", () => {
  pre.classList.toggle("word-wrap", wrapCheckbox.checked);
  renderViewerText();
});

document.querySelector("#btn-close").addEventListener("mousedown", () => {
  win.close().catch(() => {});
});

const VIEW_CHUNK = 256 * 1024;
let viewState = null;
let loading = false;
let loadId = 0;

function currentSyntaxTheme() {
  return document.documentElement.classList.contains("theme-dark") ? "dark" : "light";
}

function renderViewerText() {
  if (!viewState) return;
  const state = viewState;
  const scrollTop = pre.scrollTop;
  const style = getComputedStyle(pre);
  if (measureContext) measureContext.font = style.font;
  const availableWidth = Math.max(
    1,
    pre.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight)
  );
  const lines = state.text.split("\n");
  const hasHighlight =
    Array.isArray(state.highlightedLines) &&
    state.highlightedText === state.text && state.highlightedTheme === currentSyntaxTheme();
  const fragment = document.createDocumentFragment();
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].endsWith("\r") ? lines[i].slice(0, -1) : lines[i];
    const lineElement = document.createElement("span");
    lineElement.className = "view-line";
    if (hasHighlight && state.highlightedLines[i] !== undefined) {
      lineElement.innerHTML = state.highlightedLines[i];
    } else {
      lineElement.textContent = line;
    }
    fragment.appendChild(lineElement);
    const measured = line.replace(/\t/g, "        ");
    if (
      wrapCheckbox.checked &&
      measureContext &&
      measureContext.measureText(measured).width > availableWidth
    ) {
      const marker = document.createElement("span");
      marker.className = "wrap-marker";
      marker.setAttribute("aria-hidden", "true");
      fragment.appendChild(marker);
    }
    if (i < lines.length - 1) fragment.appendChild(document.createElement("br"));
  }
  pre.replaceChildren(fragment);
  pre.scrollTop = scrollTop;
}

function syntaxExtensionForPath(path) {
  const name = path.split(/[\\/]/).pop() || "";
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
  const aliases = { mjs: "js", cjs: "js", htm: "html", yml: "yaml", markdown: "md", mdown: "md" };
  return aliases[ext] || ext;
}

async function highlightCodeText(state) {
  const sourceText = state.text;
  // The backend limit is 2 MiB of UTF-8 bytes; measure the same way here so
  // the error is localized. Strings up to 512K UTF-16 units always fit.
  const utf8Bytes =
    sourceText.length <= 512 * 1024
      ? sourceText.length
      : new TextEncoder().encode(sourceText).length;
  if (utf8Bytes > 2 * 1024 * 1024) {
    state.syntaxExtension = null;
    state.highlightedText = null;
    hint.textContent = t("view.syntaxLimit");
    renderViewerText();
    return;
  }
  const theme = currentSyntaxTheme();
  const requestId = (state.highlightRequestId || 0) + 1;
  state.highlightRequestId = requestId;
  try {
    const lines = await invoke("highlight_code_text", {
      text: sourceText,
      extension: state.syntaxExtension,
      dark: theme === "dark",
    });
    if (
      viewState !== state ||
      state.text !== sourceText ||
      state.highlightRequestId !== requestId ||
      currentSyntaxTheme() !== theme
    ) {
      return;
    }
    if (lines === null) {
      state.syntaxExtension = null;
      state.highlightedText = sourceText;
      state.highlightedTheme = theme;
      state.highlightedLines = null;
      renderViewerText();
      return;
    }
    state.highlightedText = sourceText;
    state.highlightedTheme = theme;
    state.highlightedLines = lines;
    renderViewerText();
  } catch (err) {
    if (viewState === state && state.text === sourceText) {
      state.syntaxExtension = null;
      hint.textContent = String(err);
      renderViewerText();
    }
  }
}

async function loadFile(path) {
  if (!path) return;
  const requestId = ++loadId;
  const name = path.split(/[\\/]/).pop() || path;
  const title = t("view.title", { name });
  titleEl.textContent = title;
  win.setTitle(title).catch(() => {});
  hint.textContent = "";
  viewState = null;
  loading = false;

  if (/\.(jpe?g|png|gif|webp|bmp)$/i.test(path)) {
    pre.hidden = true;
    wrapOption.hidden = true;
    imageContainer.hidden = false;
    image.removeAttribute("src");
    image.alt = name;
    try {
      const authorizedPath = await invoke("authorize_view_image", { path });
      if (requestId !== loadId) return;
      image.onerror = () => {
        if (requestId === loadId) hint.textContent = t("view.imageError");
      };
      image.src = convertFileSrc(authorizedPath);
    } catch (err) {
      if (requestId !== loadId) return;
      hint.textContent = String(err);
    }
    return;
  }

  image.removeAttribute("src");
  imageContainer.hidden = true;
  pre.hidden = false;
  wrapOption.hidden = false;
  try {
    const info = await invoke("path_info", { path }).catch(() => null);
    if (requestId !== loadId) return;
    // Unknown size (-1) disables the size check; empty reads stop the loading.
    const fileSize = info ? info.size : -1;
    const firstChunk = await invoke("read_file_chunk", { path, offset: 0, limit: VIEW_CHUNK });
    if (requestId !== loadId) return;
    const syntaxExtension = syntaxExtensionForPath(path);
    viewState = {
      path,
      fileSize,
      loaded: firstChunk.bytesRead,
      done: firstChunk.bytesRead === 0,
      text: firstChunk.text,
      syntaxExtension,
      highlightedText: null,
      highlightedTheme: null,
      highlightedLines: null,
    };
    pre.classList.toggle("word-wrap", wrapCheckbox.checked);
    renderViewerText();
    highlightCodeText(viewState);
    pre.focus();
  } catch (err) {
    if (requestId !== loadId) return;
    viewState = null;
    pre.textContent = "";
    hint.textContent = String(err);
  }
}

pre.addEventListener("scroll", async () => {
  if (!viewState || loading) return;
  const state = viewState;
  const nearBottom = pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 200;
  const fullyLoaded = state.fileSize >= 0 && state.loaded >= state.fileSize;
  if (!nearBottom || state.done || fullyLoaded) return;
  loading = true;
  try {
    const chunk = await invoke("read_file_chunk", {
      path: state.path,
      offset: state.loaded,
      limit: VIEW_CHUNK,
    });
    if (viewState !== state) return;
    if (chunk.bytesRead > 0) {
      state.text += chunk.text;
      state.loaded += chunk.bytesRead;
      renderViewerText();
      if (state.syntaxExtension !== null) highlightCodeText(state);
    } else {
      state.done = true;
    }
  } catch (err) {
    if (viewState === state) hint.textContent = String(err);
  } finally {
    if (viewState === state) loading = false;
  }
});

new ResizeObserver(() => renderViewerText()).observe(pre);

document.addEventListener("keydown", (ev) => {
  const isMac = /Mac|iPhone|iPad|iPod/.test(navigator.platform) || /Mac/.test(navigator.userAgent);
  if ((isMac ? ev.metaKey : ev.ctrlKey) && ev.key.toLowerCase() === "a" && !pre.hidden) {
    ev.preventDefault();
    const selection = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(pre);
    selection.removeAllRanges();
    selection.addRange(range);
    return;
  }
  if (ev.key === "Escape") {
    ev.preventDefault();
    win.close().catch(() => {});
  }
});

win.listen("view-open", ({ payload }) => loadFile(payload && payload.path)).catch(() => {});
emit("view-window-ready").catch(() => {});
