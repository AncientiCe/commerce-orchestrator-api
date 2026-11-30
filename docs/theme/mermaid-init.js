// Renders ```mermaid code blocks as diagrams.
//
// mdBook emits them as <pre><code class="language-mermaid">. They are swapped
// for <div class="mermaid"> and rendered by a pinned Mermaid release, loaded
// only on pages that have a diagram. On GitHub the same blocks render natively.
(function () {
  "use strict";

  var MERMAID_URL = "https://cdn.jsdelivr.net/npm/mermaid@11.4.1/dist/mermaid.min.js";
  var DARK_THEMES = ["coal", "navy", "ayu"];

  var blocks = document.querySelectorAll("pre > code.language-mermaid");
  if (blocks.length === 0) {
    return;
  }

  blocks.forEach(function (code) {
    var diagram = document.createElement("div");
    diagram.className = "mermaid";
    diagram.textContent = code.textContent;
    code.parentElement.replaceWith(diagram);
  });

  var root = document.documentElement;
  var dark = DARK_THEMES.some(function (theme) {
    return root.classList.contains(theme);
  });

  var script = document.createElement("script");
  script.src = MERMAID_URL;
  script.crossOrigin = "anonymous";
  script.onload = function () {
    window.mermaid.initialize({
      startOnLoad: false,
      securityLevel: "strict",
      theme: dark ? "dark" : "default",
    });
    window.mermaid.run();
  };
  document.head.appendChild(script);
})();
