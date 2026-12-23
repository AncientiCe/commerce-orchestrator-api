// The receipt: each button shows one checkout outcome.
const picks = [...document.querySelectorAll(".picks button")];
for (const pick of picks) {
  pick.addEventListener("click", () => {
    for (const other of picks) {
      const chosen = other === pick;
      other.setAttribute("aria-pressed", String(chosen));
      const receipt = document.getElementById(other.getAttribute("aria-controls"));
      receipt.hidden = !chosen;
      receipt.classList.add("feed");
    }
  });
}

// Copy buttons exist only where the browser can copy.
if (navigator.clipboard) {
  for (const block of document.querySelectorAll(".cmd")) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = "Copy";
    button.setAttribute("aria-describedby", block.querySelector("h3").id);
    button.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(block.querySelector("code").textContent);
        button.textContent = "Copied";
      } catch {
        button.textContent = "Copy failed";
      }
      setTimeout(() => (button.textContent = "Copy"), 2000);
    });
    block.append(button);
  }
}
