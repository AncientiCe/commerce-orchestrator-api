// The harbour: one 3D scene behind the page. Scrolling moves the camera between
// the sections, and each section's shot below says what the harbour looks like there.
import * as T from "./three.js";

const HEAD = 'Bahnschrift,"DIN Alternate","Roboto Condensed","Arial Narrow",sans-serif';
const STANDARDS = [
  ["UCP", "#e4572e"], ["ACP", "#1f8a70"], ["A2A", "#2f5fb3"],
  ["MCP", "#7a3b69"], ["AP2", "#d9902f"], ["MPP", "#b23a48"],
];
const BACKENDS = ["CATALOG", "PRICING", "TAX", "GEO", "PAYMENT", "RECEIPT"];
const GATES = ["KEY", "CART", "PRICE", "PLACE", "AMOUNT", "PAY"];
const PITCH = 12;
const berth = (i) => (i - 2.5) * PITCH;
const gateX = (i) => -25 + i * 10;
const AMOUNT_GATE = 4;

const SKIES = {
  dawn: { top: "#2b4a73", low: "#ffb486", sea: "#1d6672", sun: "#ffd2a1", light: 2.5, fill: 1.5 },
  morning: { top: "#3f8fbd", low: "#ffe3c2", sea: "#16808a", sun: "#fff0d6", light: 3, fill: 1.9 },
  storm: { top: "#2a343d", low: "#7d8a86", sea: "#25474c", sun: "#a9b7b5", light: 1.1, fill: 1.3 },
  day: { top: "#2b86c4", low: "#d4eef0", sea: "#128a93", sun: "#fff6e2", light: 3.2, fill: 2 },
  gold: { top: "#4a6fa0", low: "#ffc48f", sea: "#1b717c", sun: "#ffca8a", light: 3, fill: 1.6 },
  night: { top: "#070d22", low: "#28406a", sea: "#0b2438", sun: "#cfdcff", light: 0.7, fill: 0.75 },
};

// eye, look: camera. in: how many ships have arrived. ropes, broken, deck, away, gates, crate, night, sign: 0 to 1.
const REST = { in: 6, ropes: 0, broken: 0, deck: 1, away: 0, gates: 0, crate: 0, night: 0, sign: 0 };
const SHOTS = {
  hero: { ...REST, eye: [-14, 5.5, 60], look: [-3, 7.5, 0], sky: "dawn", in: 0, deck: 0 },
  one: { ...REST, eye: [-46, 17, 44], look: [-24, 2, -4], sky: "morning", in: 1, ropes: 1 / 6, deck: 0 },
  many: { ...REST, eye: [-10, 40, 68], look: [1, 0, -2], sky: "morning", ropes: 1, deck: 0 },
  change: { ...REST, eye: [22, 13, 56], look: [4, 4.5, -4], sky: "storm", ropes: 1, broken: 1, deck: 0 },
  harbour: { ...REST, eye: [-8, 21, 72], look: [2, 4, -6], sky: "day", sign: 1 },
  checkout: { ...REST, eye: [-20, 11, 27], look: [-11, 3.4, -2], sky: "gold", away: 1, gates: 1, crate: 0.3 },
  amount: { ...REST, eye: [10, 9, 25], look: [17, 3.4, -2], sky: "gold", away: 1, gates: 1, crate: 0.8 },
  run: { ...REST, eye: [34, 8, 62], look: [37, 9.5, -6], sky: "night", night: 1, sign: 1 },
};
STANDARDS.forEach(([name], i) => {
  SHOTS[name] = { ...REST, eye: [berth(i) + (i % 2 ? 7 : -7), 5.5 + (i % 3), 30], look: [berth(i), 3.4, 4], sky: i < 4 ? "day" : "gold" };
});

const clamp = (v, a = 0, b = 1) => Math.min(b, Math.max(a, v));
const ease = (t) => t * t * (3 - 2 * t);
const mix = (a, b, t) => a + (b - a) * t;
let seed = 7;
const rand = (a = 0, b = 1) => { seed = (seed * 16807) % 2147483647; return a + (b - a) * (seed / 2147483647); };

/* ---------- modelling kit: many coloured parts, one mesh ---------- */

const tone = new T.MeshLambertMaterial({ vertexColors: true, flatShading: true });
const glow = new T.MeshLambertMaterial({ color: "#35505c", emissive: "#ffc56b", emissiveIntensity: 0 });

class Kit {
  positions = [];
  colors = [];
  add(geometry, color, x = 0, y = 0, z = 0, ry = 0, rx = 0, rz = 0) {
    const flat = geometry.index ? geometry.toNonIndexed() : geometry.clone();
    flat.rotateX(rx).rotateZ(rz).rotateY(ry).translate(x, y, z);
    const c = new T.Color(color), p = flat.attributes.position;
    for (let i = 0; i < p.count; i++) {
      this.positions.push(p.getX(i), p.getY(i), p.getZ(i));
      this.colors.push(c.r, c.g, c.b);
    }
    return this;
  }
  box(color, w, h, d, x, y, z, ry) { return this.add(new T.BoxGeometry(w, h, d), color, x, y + h / 2, z, ry); }
  post(color, r1, r2, h, x, y, z, sides = 8) { return this.add(new T.CylinderGeometry(r1, r2, h, sides), color, x, y + h / 2, z); }
  roof(color, w, h, d, x, y, z, ry = 0) {
    const s = new T.Shape();
    s.moveTo(-w / 2, 0); s.lineTo(w / 2, 0); s.lineTo(0, h);
    return this.add(new T.ExtrudeGeometry(s, { depth: d, bevelEnabled: false }).translate(0, 0, -d / 2), color, x, y, z, ry);
  }
  mesh(material = tone) {
    const g = new T.BufferGeometry();
    g.setAttribute("position", new T.Float32BufferAttribute(this.positions, 3));
    g.setAttribute("color", new T.Float32BufferAttribute(this.colors, 3));
    g.computeVertexNormals();
    const m = new T.Mesh(g, material);
    m.castShadow = m.receiveShadow = true;
    return m;
  }
}

const signs = [];
function sign(text, w, h, paper, ink, fit = 0.8) {
  const c = document.createElement("canvas");
  c.height = 128; c.width = Math.round((128 * w) / h);
  const g = c.getContext("2d");
  g.fillStyle = paper; g.fillRect(0, 0, c.width, c.height);
  let size = 128 * fit;
  g.font = `700 ${size}px ${HEAD}`;
  size *= Math.min(1, (c.width * 0.9) / g.measureText(text).width);
  g.font = `700 ${size}px ${HEAD}`;
  g.fillStyle = ink; g.textAlign = "center"; g.textBaseline = "alphabetic";
  g.fillText(text, c.width / 2, 64 + size * 0.36);
  const map = new T.CanvasTexture(c);
  map.colorSpace = T.SRGBColorSpace; map.anisotropy = 8;
  const m = new T.Mesh(new T.PlaneGeometry(w, h), new T.MeshLambertMaterial({ map, emissive: "#ffffff", emissiveMap: map, emissiveIntensity: 0.12 }));
  signs.push(m.material);
  return m;
}
const place = (mesh, x, y, z) => { mesh.position.set(x, y, z); return mesh; };

/* ---------- models ---------- */

function ship([name, color]) {
  const g = new T.Group(), k = new Kit(), w = new Kit();
  const outline = (s) => {
    const p = new T.Shape();
    p.moveTo(-5.2 * s, -1.25 * s); p.lineTo(2.9 * s, -1.5 * s); p.quadraticCurveTo(4.8 * s, -1.2 * s, 6.2 * s, 0);
    p.quadraticCurveTo(4.8 * s, 1.2 * s, 2.9 * s, 1.5 * s); p.lineTo(-5.2 * s, 1.25 * s); p.closePath();
    return p;
  };
  const slab = (s, h) => {
    const e = new T.ExtrudeGeometry(outline(s), { depth: h, bevelEnabled: false, curveSegments: 5 });
    return e.rotateX(-Math.PI / 2);
  };
  k.add(slab(0.9, 0.7), "#7c2a22", 0, -0.55, 0);
  k.add(slab(0.95, 0.9), color, 0, 0.15, 0);
  k.add(slab(1, 0.4), color, 0, 1.05, 0);
  k.add(slab(0.97, 0.06), "#d8c6a3", 0, 1.45, 0);
  k.add(slab(0.985, 0.12), "#fff4e0", 0, 0.93, 0);
  // bridge, funnel, mast
  k.box("#fff6e6", 1.7, 1.5, 2.2, -4, 1.5, 0).box("#fff6e6", 1.5, 0.9, 1.8, -4, 3, 0).box("#f1e2c8", 2, 0.12, 2.6, -4, 3, 0).box("#33474f", 1.7, 0.14, 2, -4, 3.9, 0);
  k.post(color, 0.32, 0.38, 1.4, -4.3, 4, 0).post("#fff4e0", 0.34, 0.34, 0.28, -4.3, 4.8, 0);
  k.post("#33474f", 0.05, 0.07, 3, 4.7, 1.5, 0, 5).post("#33474f", 0.05, 0.05, 1.3, -3.6, 4, 0, 5);
  w.box("#fff", 0.04, 0.4, 1.5, -3.24, 3.3, 0);
  for (const z of [-1, 1]) for (let i = 0; i < 3; i++) w.box("#fff", 0.3, 0.3, 0.04, -4.5 + i * 0.5, 2.1, z * 1.11);
  // cargo: back row varied, front row painted with the standard's name
  const cargo = ["#e8b04b", "#e4e0d0", "#4d8fa8", "#c65b3c", "#6f9f6b", "#efe3c4"];
  for (let r = 0; r < 2; r++) for (let i = 0; i < 3; i++) {
    k.box(cargo[(i * 2 + r + name.length + name.charCodeAt(0)) % 6], 1.94, 0.95, 1.15, -1.9 + i * 2 + 0.05, 1.5 + r, -0.62);
    k.box(color, 1.94, 0.95, 1.15, -1.9 + i * 2 + 0.05, 1.5 + r, 0.62);
  }
  k.box(cargo[name.charCodeAt(1) % 6], 1.94, 0.95, 1.15, 0.15, 3.5, -0.62).box(cargo[name.charCodeAt(2) % 6], 1.94, 0.95, 1.15, -1.85, 3.5, -0.62);
  g.add(k.mesh(), w.mesh(glow), place(sign(name, 5.9, 1.9, color, "#fff8ea", 1.05), 0.15, 2.48, 1.22));
  // pennant
  const f = new T.Mesh(new T.ConeGeometry(0.42, 1.5, 3), new T.MeshLambertMaterial({ color, flatShading: true }));
  f.rotation.z = Math.PI / 2; f.scale.z = 0.12; f.position.set(3.95, 4.1, 0); f.castShadow = true;
  g.add(f);
  return g;
}

function shore() {
  const g = new T.Group(), k = new Kit(), w = new Kit();
  const land = (pts, h, color, y) => {
    const s = new T.Shape();
    pts.forEach(([x, z], i) => (i ? s.lineTo(x, -z) : s.moveTo(x, -z)));
    k.add(new T.ExtrudeGeometry(s, { depth: h, bevelEnabled: false }).rotateX(-Math.PI / 2), color, 0, y, 0);
  };
  const coast = [[-58, -14], [-48, -11], [-39, -10], [39, -10], [47, -7], [54, -1], [61, -2], [64, -12], [78, -20], [90, -60], [-90, -60], [-76, -24]];
  land(coast.map(([x, z]) => [x * 1.025, z + 1.1]), 1.6, "#e9c891", -1.2);
  land(coast, 1.6, "#7fae6b", -0.75);
  land([[-39, -10.05], [39, -10.05], [41, -28], [-41, -28]], 1.7, "#dfcfae", -0.75);
  // six backends
  const walls = ["#f6e7c8", "#f3d9b1", "#fbeedb", "#eed7c0", "#f6e7c8", "#f3dfc0"], roofs = ["#c8553d", "#b8483a", "#d2694a", "#a9453a", "#c8553d", "#b8483a"];
  BACKENDS.forEach((name, i) => {
    const x = berth(i), z = -20;
    k.box(walls[i], 8.4, 4, 7, x, 0.9, z).roof(roofs[i], 9.4, 2.6, 7.8, x, 4.9, z);
    k.box("#5b4636", 2.8, 2.5, 0.12, x, 0.9, z + 3.52).box("#7a5f49", 1.25, 2.3, 0.14, x - 0.7, 0.9, z + 3.53).box("#7a5f49", 1.25, 2.3, 0.14, x + 0.7, 0.9, z + 3.53);
    k.box("#8c5a45", 0.7, 1.8, 0.7, x + 2.4, 6, z - 1.5);
    for (const s of [-3, 3]) w.box("#fff", 0.9, 1.1, 0.1, x + s, 2, z + 3.5);
    w.post("#fff", 0.42, 0.42, 0.1, x, 5.6, z + 3.93, 10);
    g.add(place(sign(name, 6.4, 1.15, "#17384a", "#ffe9c4", 0.8), x, 4.25, z + 3.96));
    k.box("#c98a4b", 1, 1, 1, x + 3.4, 0.95, z + 4.8, 0.3).box("#b87a3f", 0.8, 0.8, 0.8, x + 2.4, 0.95, z + 5.1, -0.2);
  });
  // the town climbs the hill behind them
  const terrace = [[-31, 2.5], [-37, 4.6], [-43, 7], [-49, 9.8]];
  terrace.forEach(([z, y], r) => {
    k.box(["#76a563", "#6d9c5d", "#649357", "#5b8a52"][r], 150 - r * 14, y + 1, 16, 0, -1, z - 6);
    for (let x = -62 + r * 6; x < 62 - r * 6; x += rand(4, 7)) {
      if (rand() < 0.24) {
        const h = rand(2.6, 4.4);
        k.post("#6b4b34", 0.16, 0.2, 0.8, x, y, z, 5).add(new T.ConeGeometry(1.1, h, 6), rand() < 0.5 ? "#3f7a55" : "#4f8a55", x, y + 0.6 + h / 2, z);
        continue;
      }
      const wd = rand(2.6, 4), h = rand(2, 4.2), d = 3;
      k.box(["#fbeedb", "#f3d2b0", "#eec4a2", "#e8d9c5", "#f7e2c4"][Math.floor(rand(0, 5))], wd, h, d, x, y, z).roof(["#c8553d", "#a9453a", "#d47a52", "#8d4a45"][Math.floor(rand(0, 4))], wd + 0.5, 1.4, d + 0.5, x, y + h, z);
      for (let a = 0; a < h - 1.2; a += 1.3) for (const s of [-0.7, 0.7]) if (rand() < 0.8) w.box("#fff", 0.5, 0.65, 0.08, x + s, y + 0.7 + a, z + d / 2);
    }
  });
  for (let i = 0; i < 60; i++) {
    const s = i % 2 ? 1 : -1, x = s * rand(44, 74), z = rand(-52, -18), h = rand(2.5, 5);
    k.post("#6b4b34", 0.18, 0.22, 1, x, 0.6, z, 5).add(new T.ConeGeometry(1.3, h, 6), rand() < 0.5 ? "#3f7a55" : "#57915a", x, 1.2 + h / 2, z);
  }
  // hills, paler with distance
  for (const [x, z, r, h, c] of [[-70, -85, 46, 24, "#5f8f78"], [10, -95, 60, 30, "#6b9a86"], [80, -88, 48, 26, "#5f8f78"], [-130, -150, 80, 52, "#86aca6"], [-20, -170, 90, 64, "#93b5b0"], [110, -160, 90, 56, "#86aca6"]])
    k.add(new T.ConeGeometry(r, h, 9), c, x, h / 2 - 2, z, rand(0, 3));
  // lighthouse
  const lx = 56, lz = -8;
  k.post("#8a8578", 3.6, 5, 2, lx, 0, lz, 9);
  for (let i = 0; i < 5; i++) k.post(i % 2 ? "#fff6e6" : "#d3452f", 1.55 - i * 0.14, 1.7 - i * 0.14, 2.3, lx, 2 + i * 2.3, lz, 12);
  k.post("#33474f", 1.4, 1.4, 0.25, lx, 13.5, lz, 12).add(new T.ConeGeometry(1.25, 1.3, 12), "#d3452f", lx, 16, lz);
  w.post("#fff", 0.8, 0.8, 1.6, lx, 13.75, lz, 10);
  g.add(k.mesh(), w.mesh(glow));
  return g;
}

function ropes(color, i) {
  // One rope to every backend, laid out so the draw range grows all six together.
  const SEG = 40, tubes = BACKENDS.map((_, j) => {
    const a = new T.Vector3(berth(i) + (j - 2.5) * 0.8, 3.6, 12.6), b = new T.Vector3(berth(j) + (i - 2.5) * 1.1, 5, -16);
    const m = a.clone().lerp(b, 0.5); m.y += 5 + ((i * 7 + j * 5) % 6) * 1.1;
    return new T.TubeGeometry(new T.QuadraticBezierCurve3(a, m, b), SEG, 0.13, 5).toNonIndexed().attributes.position.array;
  });
  const per = tubes[0].length / SEG, out = [];
  for (let s = 0; s < SEG; s++) for (const t of tubes) for (let n = s * per; n < (s + 1) * per; n++) out.push(t[n]);
  const g = new T.BufferGeometry();
  g.setAttribute("position", new T.Float32BufferAttribute(out, 3));
  g.computeVertexNormals();
  const m = new T.Mesh(g, new T.MeshLambertMaterial({ color }));
  m.castShadow = true; m.frustumCulled = false; m.userData = { total: out.length / 3, step: (per / 3) * 6, color: new T.Color(color) };
  return m;
}

function pier(i) {
  // Every ship asks for its own: each pier has another width, height and angle.
  const k = new Kit(), x = berth(i), wood = ["#a87446", "#8d5f3b", "#b98855", "#7c5638", "#9c6b41", "#c39763"][i];
  for (let n = 0; n < 11; n++) {
    const z = -9.6 + n * 1.85, y = 0.55 + (i % 3) * 0.3, dx = Math.sin(n * 0.5 + i) * 0.8;
    k.box(wood, 1.8 + (i % 4) * 0.7, 0.22, 1.6, x + dx, y, z, Math.sin(n + i) * 0.1);
    if (n % 2) for (const s of [-1, 1]) k.post("#6a482f", 0.14, 0.16, 3.4, x + dx + s * (0.9 + (i % 4) * 0.3), y - 2.9, z, 5);
  }
  return k.mesh();
}

function harbour() {
  const g = new T.Group(), k = new Kit(), w = new Kit(), moving = [];
  k.box("#c9c2b0", 80, 4, 14, 0, -2.6, -3.4).box("#e3dcc9", 80, 0.1, 14, 0, 1.4, -3.4).box("#ffc93c", 80, 0.14, 0.4, 0, 1.44, 3.2).box("#4a5a60", 66, 0.12, 2, 0, 1.46, 0.4);
  for (let x = -38; x <= 38; x += 4) k.post("#33474f", 0.22, 0.28, 0.6, x, 1.5, 2.8, 7);
  for (let x = -39; x <= 39; x += 3) k.box("#2c3a40", 0.7, 1.5, 0.3, x, -0.5, 3.7);
  // terminal
  k.box("#f7efe0", 62, 3.2, 4.2, 0, 1.5, -7.6).box("#17384a", 63, 0.4, 5, 0, 4.7, -7.6);
  for (let x = -30; x <= 30; x += 2) w.box("#fff", 1.5, 1.5, 0.1, x, 2.4, -5.48);
  // the name board rises out of the roof
  const board = new T.Group(), back = new Kit().box("#17384a", 37.4, 3.3, 0.3, 0, 5.75, -7.4);
  for (const x of [-15, 0, 15]) back.box("#33474f", 0.25, 1, 0.25, x, 4.9, -7.4);
  board.add(place(sign("COMMERCE ORCHESTRATOR", 37, 3, "#17384a", "#fff3dc", 0.86), 0, 7.4, -7.2), back.mesh());
  g.add(board);
  // cranes
  for (const [n, x] of [-30, -20, 20, 30].entries()) {
    const c = "#ef7b2d";
    for (const s of [-2, 2]) k.box(c, 0.45, 9, 0.45, x + s, 1.5, -2).box(c, 0.45, 9, 0.45, x + s, 1.5, 2.2).box(c, 0.35, 0.35, 4.2, x + s, 6, 0.1);
    k.box(c, 4.4, 0.45, 0.45, x, 10.2, -2).box(c, 4.4, 0.45, 0.45, x, 10.2, 2.2).box(c, 0.7, 0.6, 17, x - 0.8, 10.6, 3).box(c, 0.7, 0.6, 17, x + 0.8, 10.6, 3);
    k.box(c, 0.4, 4, 0.4, x, 11, 1).box("#fff6e6", 1.4, 1.2, 1.4, x, 9.3, -1);
    k.add(new T.BoxGeometry(0.14, 0.14, 11), c, x, 13, 6, 0, 0.38).add(new T.BoxGeometry(0.14, 0.14, 7), c, x, 13, -2, 0, -0.55);
    const load = new Kit().box("#33474f", 1.2, 0.3, 1.2, 0, 4.3, 0).box("#33474f", 0.07, 4.2, 0.07, -0.5, 0.9, 0).box("#33474f", 0.07, 4.2, 0.07, 0.5, 0.9, 0)
      .box(STANDARDS[n + 1][1], 2, 0.95, 1.15, 0, 0, 0).mesh();
    load.position.set(x, 5.6, 6); moving.push(load); g.add(load);
  }
  // neat roads, one per backend
  for (let i = 0; i < 6; i++) k.box("#4a5a60", 2.4, 0.08, 7, berth(i), 0.95, -13).box("#ffe9c4", 0.14, 0.1, 5, berth(i), 0.97, -13);
  const vans = BACKENDS.map((_, i) => {
    const v = new Kit().box(STANDARDS[i][1], 1.1, 0.9, 1.6, 0, 0.3, 0.3).box("#fff6e6", 1.1, 0.7, 0.7, 0, 0.3, -0.9).box("#26343a", 1.2, 0.3, 2, 0, 0.05, 0).mesh();
    v.position.set(berth(i), 1, -12); g.add(v); return v;
  });
  g.add(k.mesh(), w.mesh(glow));
  return { group: g, board, loads: moving, vans };
}

function gates() {
  const g = new T.Group();
  const lamps = GATES.map((name, i) => {
    const k = new Kit(), x = gateX(i);
    for (const z of [-1.3, 2.1]) k.box("#17384a", 0.5, 3.7, 0.5, x, 0, z);
    k.box("#17384a", 0.7, 1.3, 4, x, 3.5, 0.4).box("#17384a", 4.4, 1.5, 0.3, x, 3.6, 2.3);
    g.add(k.mesh(), place(sign(name, 4.1, 1.2, "#fff3dc", "#17384a", 0.92), x, 4.35, 2.47));
    const lamp = new T.Mesh(new T.SphereGeometry(0.42, 14, 10), new T.MeshBasicMaterial());
    g.add(place(lamp, x, 5.5, 2.3));
    return lamp;
  });
  return { group: g, lamps };
}

/* ---------- scene ---------- */

export function start(canvas, sections, still) {
  const gl = new T.WebGLRenderer({ canvas, antialias: true, powerPreference: "high-performance" });
  gl.shadowMap.enabled = true; gl.shadowMap.type = T.PCFShadowMap;
  const scene = new T.Scene(), camera = new T.PerspectiveCamera(34, 1, 0.5, 700);
  scene.fog = new T.Fog("#fff", 70, 330);

  const sky = new T.Mesh(new T.SphereGeometry(400, 24, 16), new T.ShaderMaterial({
    side: T.BackSide, depthWrite: false, fog: false,
    uniforms: { top: { value: new T.Color() }, low: { value: new T.Color() }, sun: { value: new T.Color() }, night: { value: 0 } },
    vertexShader: "varying vec3 d;void main(){d=normalize(position);gl_Position=projectionMatrix*modelViewMatrix*vec4(position,1.);}",
    fragmentShader: `uniform vec3 top,low,sun;uniform float night;varying vec3 d;
      float hash(vec3 p){return fract(sin(dot(p,vec3(12.9,78.2,37.7)))*43758.5);}
      void main(){vec3 n=normalize(d);vec3 c=mix(low,top,smoothstep(-.02,.42,n.y));
      float s=dot(n,normalize(vec3(.34,.17,-1.)));
      c=mix(c,sun,smoothstep(.93,1.,s)*.45*(1.-night*.6));c=mix(c,sun*1.08,smoothstep(.9982,.9985,s)*(1.-night*.15));
      vec3 cell=floor(n*420.);c+=night*step(.9985,hash(cell))*smoothstep(.05,.3,n.y)*.8;
      gl_FragColor=vec4(c,1.);
      #include <colorspace_fragment>
      }`,
  }));
  scene.add(sky);

  const hemi = new T.HemisphereLight("#fff", "#5c7a70", 1.5), key = new T.DirectionalLight("#fff", 3), front = new T.DirectionalLight("#ffe9d2", 1);
  key.position.set(-46, 50, 34); front.position.set(30, 14, 60);
  key.castShadow = true; key.shadow.mapSize.set(2048, 2048); key.shadow.bias = -0.0006; key.shadow.normalBias = 0.05;
  Object.assign(key.shadow.camera, { left: -66, right: 66, top: 50, bottom: -50, near: 5, far: 170 });
  scene.add(hemi, key, front);

  const N = 110, seaGeo = new T.PlaneGeometry(400, 230, N, N).rotateX(-Math.PI / 2).translate(0, 0, 40);
  const seaMat = new T.MeshStandardMaterial({ flatShading: true, roughness: 0.3, metalness: 0.1 }), clock = { value: 0 };
  seaMat.onBeforeCompile = (shader) => {
    shader.uniforms.clock = clock;
    shader.vertexShader = shader.vertexShader.replace("void main() {", "varying float crest;varying vec2 at;void main() {").replace("#include <begin_vertex>", "#include <begin_vertex>\ncrest=position.y;at=position.xz;");
    shader.fragmentShader = shader.fragmentShader.replace("void main() {", "varying float crest;varying vec2 at;uniform float clock;void main() {")
      .replace("#include <color_fragment>", `vec3 facet=normalize(cross(dFdx(vec3(at.x,crest,at.y)),dFdy(vec3(at.x,crest,at.y))));
        diffuseColor.rgb*=1.+facet.x*1.7+crest*.32;
        vec2 q=at/vec2(6.,1.7)+vec2(clock*.05,0.);q.x+=floor(q.y)*.37;vec2 c=floor(q),f=fract(q)-.5;
        float h=fract(sin(dot(c,vec2(12.9,78.2)))*43758.5),len=.12+.3*fract(h*57.);
        float dash=step(.8,h)*step(abs(f.x),len*(.6+.4*sin(clock*1.3+h*90.)))*step(abs(f.y),.05);
        diffuseColor.rgb=mix(diffuseColor.rgb,vec3(.93,.98,.95),dash*.6*smoothstep(150.,60.,length(at)));`);
  };
  const sea = new T.Mesh(seaGeo, seaMat), sp = seaGeo.attributes.position;
  for (let i = 0; i < sp.count; i++) { sp.setX(i, sp.getX(i) + rand(-1.5, 1.5)); sp.setZ(i, sp.getZ(i) + rand(-1, 1)); }
  sea.receiveShadow = true;
  scene.add(sea, shore());

  const fleet = STANDARDS.map((s, i) => {
    const m = ship(s);
    // where each ship waits at sea before it arrives
    m.userData.far = [[-3, 27], [24, 17], [-48, 6], [46, 36], [8, 7], [40, 5]][i];
    scene.add(m);
    return m;
  });
  const lines = STANDARDS.map(([, c], i) => ropes(c, i)), piers = STANDARDS.map((_, i) => pier(i));
  scene.add(...lines, ...piers);
  const port = harbour(), check = gates();
  check.group.position.y = 1.5;
  port.group.add(check.group);
  scene.add(port.group);
  const crateMat = [new T.Color("#ffc93c"), new T.Color("#d3301c")];
  const crate = new Kit().box("#fff", 2, 1.5, 1.6, 0, 0, 0).mesh(new T.MeshLambertMaterial({ color: "#ffc93c" }));
  const label = place(sign("55.00", 1.7, 0.8, "#fff8ea", "#17384a", 0.9), 0, 0.8, 0.82), wrong = place(sign("54.00", 1.7, 0.8, "#fff8ea", "#c4220f", 0.9), 0, 0.8, 0.82);
  crate.add(label, wrong);
  port.group.add(crate);

  const clouds = Array.from({ length: 13 }, () => {
    const k = new Kit(), n = Math.floor(rand(3, 6));
    for (let i = 0; i < n; i++) { const r = rand(2.6, 5); k.add(new T.IcosahedronGeometry(r, 1).scale(1.5, 0.62, 1), "#fff", (i - n / 2) * 4.4, rand(-0.6, 1), rand(-2, 2)); }
    const m = k.mesh(cloudMat); m.castShadow = m.receiveShadow = false;
    m.position.set(rand(-150, 150), rand(30, 58), rand(-150, -50)); m.scale.setScalar(rand(0.8, 1.6));
    scene.add(m); return m;
  });
  const gulls = Array.from({ length: 9 }, () => {
    const m = new T.Group();
    for (const s of [-1, 1]) {
      const b = new T.BufferGeometry();
      b.setAttribute("position", new T.Float32BufferAttribute([0, 0, -0.25, 0, 0, 0.25, s * 1.1, 0.1, 0.1], 3)); b.computeVertexNormals();
      m.add(new T.Mesh(b, gullMat));
    }
    m.userData = { r: rand(8, 22), h: rand(9, 17), a: rand(0, 6), v: rand(0.12, 0.25), x: rand(-22, 22) };
    scene.add(m); return m;
  });
  const beam = new T.Mesh(new T.ConeGeometry(7, 90, 20, 1, true).translate(0, -45, 0).rotateZ(Math.PI / 2), new T.MeshBasicMaterial({ color: "#ffe2a0", transparent: true, opacity: 0, side: T.DoubleSide, depthWrite: false, fog: false }));
  beam.position.set(56, 14.5, -8);
  const drops = [];
  for (let i = 0; i < 900; i++) { const x = rand(-45, 45), y = rand(-20, 30), z = rand(-60, -8); drops.push(x, y, z, x - 0.25, y - 1.5, z); }
  const rain = new T.LineSegments(new T.BufferGeometry().setAttribute("position", new T.Float32BufferAttribute(drops, 3)), new T.LineBasicMaterial({ color: "#dbe8e8", transparent: true, fog: false, depthWrite: false }));
  rain.frustumCulled = false;
  camera.add(rain); scene.add(camera);
  const lamp = new T.PointLight("#ffb457", 0, 60, 1.4); lamp.position.set(0, 9, 4);
  scene.add(beam, lamp);

  /* ---------- scroll to state ---------- */

  let marks = [], wide = true, mispaid = false;
  function measure() {
    const w = innerWidth, h = canvas.clientHeight || innerHeight;
    wide = w > 860;
    gl.setPixelRatio(Math.min(devicePixelRatio, wide ? 1.75 : 1.5)); gl.setSize(w, h, false);
    camera.aspect = w / h;
    // keep the subject clear of the text: right of it on wide screens, above it on phones
    if (wide) camera.setViewOffset(w, h, -w * 0.17, 0, w, h); else camera.setViewOffset(w, h, 0, h * 0.2, w, h);
    camera.updateProjectionMatrix();
    marks = sections.map((s) => { const r = s.getBoundingClientRect(); return { shot: SHOTS[s.dataset.shot], at: scrollY + (wide ? r.top + r.height / 2 : r.bottom - h / 2) }; });
  }
  const A = new T.Color(), B = new T.Color();
  const tint = (out, a, b, t) => out.copy(A.set(a)).lerp(B.set(b), t);
  const eye = new T.Vector3(), look = new T.Vector3(), mouse = { x: 0, y: 0, sx: 0, sy: 0 };
  let at = scrollY, last = 0, paid = 0;

  function frame(now) {
    const time = still ? 4 : now / 1000, dt = Math.min(0.05, time - last || 0.016); last = time;
    at = still ? scrollY : mix(at, scrollY, 1 - Math.exp(-dt * 7));
    const mid = at + innerHeight / 2;
    let i = marks.findIndex((m) => m.at > mid); i = i < 0 ? marks.length - 1 : Math.max(1, i);
    const from = marks[i - 1], to = marks[i];
    const t = ease(clamp(((mid - from.at) / (to.at - from.at) - 0.12) / 0.76)), a = from.shot, b = to.shot;
    const s = (key) => mix(a[key], b[key], t);
    const arrived = s("in"), rope = s("ropes"), broken = s("broken"), deck = s("deck"), away = s("away"), night = s("night"), gate = s("gates");

    // camera
    mouse.sx = mix(mouse.sx, mouse.x, 0.05); mouse.sy = mix(mouse.sy, mouse.y, 0.05);
    look.set(...a.look).lerp(eye.set(...b.look), t);
    const target = look.clone();
    eye.set(...a.eye).lerp(new T.Vector3(...b.eye), t);
    eye.sub(target).multiplyScalar(clamp(1.25 / camera.aspect, 1, 1.75)).add(target);
    eye.x += mouse.sx * 2.4; eye.y = Math.max(2.4, eye.y - mouse.sy * 1.2 + (still ? 0 : Math.sin(time * 0.5) * 0.12));
    camera.position.copy(eye); camera.lookAt(target);
    sky.position.copy(eye);

    // light
    const p = SKIES[a.sky], q = SKIES[b.sky], u = sky.material.uniforms;
    tint(u.top.value, p.top, q.top, t); tint(u.low.value, p.low, q.low, t); tint(u.sun.value, p.sun, q.sun, t); u.night.value = night;
    scene.fog.color.copy(u.low.value); tint(key.color, p.sun, q.sun, t); key.intensity = mix(p.light, q.light, t);
    hemi.intensity = mix(p.fill, q.fill, t); tint(hemi.color, "#ffffff", "#9db8ff", night); front.intensity = mix(p.fill, q.fill, t) * 0.55 * (1 - night * 0.7);
    tint(seaMat.color, p.sea, q.sea, t); glow.emissiveIntensity = night * 1.5; for (const m of signs) m.emissiveIntensity = 0.12 + night * 0.62;
    cloudMat.color.copy(u.low.value).lerp(A.set("#fff"), 0.6 * (1 - night)); cloudMat.emissive.copy(cloudMat.color); cloudMat.emissiveIntensity = 0.35;
    lamp.intensity = night * 110; beam.material.opacity = night * 0.16; beam.rotation.y = time * 0.35;

    rain.visible = broken > 0.02; rain.material.opacity = broken * 0.34; rain.position.y = -((time * 34) % 18);

    // sea
    const rough = 0.3 + broken * 0.42, bob = 0.13 + broken * 0.4;
    clock.value = time;
    for (let n = 0; n < sp.count; n++) {
      const x = sp.getX(n), z = sp.getZ(n);
      sp.setY(n, (Math.sin(x * 0.21 + time * 0.9) + Math.sin(z * 0.33 - time * 1.1 + x * 0.1)) * rough);
    }
    sp.needsUpdate = true;

    // ships
    fleet.forEach((m, n) => {
      const here = ease(clamp(arrived - n)), [fx, fz] = m.userData.far, moor = mix(14.4 + (n % 2) * 1.5 + broken * 2.5, 6.1, deck);
      m.position.set(mix(fx + (still ? 0 : Math.sin(time * 0.07 + n) * 2.5), berth(n), here), Math.sin(time * 1.1 + n * 1.7) * bob * 0.7, mix(fz, moor, here) + away * (34 + n * 3));
      m.rotation.set(Math.sin(time * 0.9 + n) * bob * 0.2, broken * Math.sin(n * 2.4) * 0.22 + (1 - here) * [0.1, -0.12, 0.06, 0.05, -0.08, 0.1][n], Math.sin(time * 0.8 + n * 2) * bob * 0.12);
      const l = lines[n], grown = ease(clamp(rope * 6 - n)), fall = broken * (n % 3 === 1 ? 0.35 : 1), d = l.userData;
      l.visible = grown > 0.01 && deck < 0.6;
      l.geometry.setDrawRange(0, Math.floor((grown * d.total) / d.step) * d.step);
      l.material.color.copy(d.color).lerp(A.set("#ff3b1f"), broken * 0.75);
      l.position.y = -fall * (3 + n * 0.5) - deck * 16; l.rotation.z = fall * Math.sin(n * 5) * 0.05;
      const o = piers[n];
      o.visible = grown > 0.01 && deck < 0.9; o.position.y = mix(-3.5, 0, grown) - broken * (0.5 + (n % 3) * 0.6) - deck * 6; o.rotation.z = broken * Math.sin(n * 3) * 0.05;
    });

    // harbour
    port.group.position.y = mix(-19, 0, ease(deck)); port.group.visible = deck > 0.01; port.board.position.y = mix(-4.6, 0, s("sign"));
    port.loads.forEach((m, n) => { const c = still ? 0.5 : (Math.sin(time * 0.45 + n * 1.6) + 1) / 2; m.position.z = mix(-0.6, 7, ease(c)); m.position.y = 5.7 - Math.sin(c * Math.PI) * -0.4; m.visible = gate < 0.5; });
    port.vans.forEach((m, n) => { m.position.z = mix(-10.4, -15.6, (Math.sin(time * 0.5 + n * 1.1) + 1) / 2); });
    check.group.visible = gate > 0.01; check.group.scale.y = Math.max(0.01, gate);
    const goal = s("crate") * 62, stop = gateX(AMOUNT_GATE) - 2.4 + 31;
    paid = still ? goal : mix(paid, mispaid ? Math.min(goal, stop) : goal, 0.06);
    const travel = mispaid ? Math.min(paid, stop) : paid;
    crate.visible = gate > 0.3; crate.position.set(-31 + travel, 1.6, 0.4); crate.material.color.copy(crateMat[mispaid ? 1 : 0]);
    label.visible = !mispaid; wrong.visible = mispaid;
    check.lamps.forEach((m, n) => m.material.color.set(mispaid && n === AMOUNT_GATE ? "#ff3b1f" : crate.position.x > gateX(n) - (n > AMOUNT_GATE ? 7 : 1) ? "#5dff9b" : "#ffd98a"));

    clouds.forEach((m, n) => { m.position.x += dt * (0.5 + (n % 4) * 0.25) * (still ? 0 : 1); if (m.position.x > 170) m.position.x = -170; });
    gulls.forEach((m) => {
      const g = m.userData, r = g.a + time * g.v;
      m.position.set(g.x + Math.cos(r) * g.r, g.h, 6 + Math.sin(r) * g.r * 0.7); m.rotation.y = -r;
      const flap = Math.sin(time * 6 + g.a) * 0.5; m.children[0].rotation.z = -flap; m.children[1].rotation.z = flap; m.visible = night < 0.5 && eye.y < 24;
    });
    gl.render(scene, camera);
  }

  measure();
  addEventListener("resize", () => { measure(); if (still) frame(0); });
  new ResizeObserver(() => { measure(); if (still) frame(0); }).observe(document.body);
  addEventListener("pointermove", (e) => { if (e.pointerType === "mouse") { mouse.x = e.clientX / innerWidth - 0.5; mouse.y = e.clientY / innerHeight - 0.5; } });
  if (still) { addEventListener("scroll", () => requestAnimationFrame(frame), { passive: true }); frame(0); }
  else gl.setAnimationLoop(frame);
  return { pay(isWrong) { mispaid = isWrong; if (still) frame(0); } };
}

const cloudMat = new T.MeshLambertMaterial({ color: "#fff", flatShading: true });
const gullMat = new T.MeshBasicMaterial({ color: "#fffaf0", side: T.DoubleSide });
