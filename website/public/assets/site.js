import { start } from "./harbour.js";

let harbour;
try {
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  harbour = start(document.getElementById("world"), [...document.querySelectorAll("[data-shot]")], still);
} catch (error) {
  // No WebGL: the still picture behind the canvas stays, and every word is on the page.
  console.warn("The 3D harbour could not start:", error.message);
}

const offers = [...document.querySelectorAll("[data-pay]")];
for (const offer of offers) {
  offer.addEventListener("click", () => {
    for (const other of offers) {
      const chosen = other === offer;
      other.setAttribute("aria-pressed", String(chosen));
      document.getElementById(`pay-${other.dataset.pay}`).hidden = !chosen;
    }
    harbour?.pay(offer.dataset.pay === "wrong");
  });
}

// Copying needs a secure page, so the button appears only where it works.
if (navigator.clipboard) {
  for (const block of document.querySelectorAll(".cmd")) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = "Copy";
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
