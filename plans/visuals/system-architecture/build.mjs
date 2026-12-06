// Compiles the typed diagram specs in ./diagrams into one self-contained HTML page.
//
// The page is offline on purpose: every diagram is compiled to static SVG here, so the output
// loads no CDN, no font server and no script. Run it after editing a spec or the template:
//
//   node plans/visuals/system-architecture/build.mjs
//
// The diagram compiler lives in the installed ak-diagram skill. Override its location with
// AK_DIAGRAM_DIR when the skill is installed somewhere else.

import { execFileSync } from "node:child_process";
import { homedir } from "node:os";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const skill = process.env.AK_DIAGRAM_DIR || resolve(homedir(), ".config/opencode/skills/ak-diagram");
const compiler = join(skill, "scripts/compiler/compile.mjs");

const figures = [
  { id: "topology", spec: "topology.json" },
  { id: "gate", spec: "gate.json" },
  { id: "handshake", spec: "handshake.json" },
  { id: "scopes", spec: "scopes.json" },
  { id: "removal", spec: "removal.json" },
];

const CORE_MARKER = "/* ak-diagram core SVG styles";

function compile(spec, theme) {
  return execFileSync("node", [compiler, "--input", join(here, "diagrams", spec), "--format", "svg", "--theme", theme], {
    encoding: "utf-8",
    maxBuffer: 8 * 1024 * 1024,
  });
}

/// Pull the palette rules out of the SVG and scope every selector to one figure, so ten plates
/// with different palettes can share a page without their `svg { --ak-bg }` rules fighting.
function scopeSvg(svg, cls) {
  const open = svg.indexOf("<style>");
  const close = svg.indexOf("</style>");
  if (open === -1 || close === -1) throw new Error("compiled SVG has no style block");

  let block = svg.slice(open + "<style>".length, close);
  const coreAt = block.indexOf(CORE_MARKER);
  if (coreAt !== -1) block = block.slice(0, coreAt);

  const scoped = block
    .replace(/(^|\n)svg\{/, `$1.${cls} svg{`)
    .replaceAll(".ak-diagram-root,svg.ak-diagram-svg{", `.${cls} svg.ak-diagram-svg{`)
    .replaceAll('.ak-diagram-root[data-theme="dark"],svg.ak-diagram-svg[data-theme="dark"]{', `.${cls} svg.ak-diagram-svg[data-theme="dark"]{`);

  const art = (svg.slice(0, open) + svg.slice(close + "</style>".length))
    .replace('data-motion="play"', 'data-motion="off"')
    .trim();

  return { css: scoped, art };
}

const palette = [];
const frames = [];

for (const figure of figures) {
  const parts = [];
  for (const theme of ["light", "dark"]) {
    const cls = `fig--${figure.id}-${theme}`;
    const { css, art } = scopeSvg(compile(figure.spec, theme), cls);
    palette.push(css);
    parts.push(`<div class="fig__art ${cls}" data-variant="${theme}">${art}</div>`);
  }
  frames.push(`<div class="fig__frame" data-art="${figure.id}">${parts.join("")}</div>`);
}

const coreCss = readFileSync(join(skill, "assets/diagram-core.css"), "utf-8");

let page = readFileSync(join(here, "page.template.html"), "utf-8");
page = page.replace("/*{{DIAGRAM_CSS}}*/", palette.join("\n") + "\n" + coreCss);

for (const [index, figure] of figures.entries()) {
  const marker = `<div class="fig__frame" data-art="${figure.id}"></div>`;
  if (!page.includes(marker)) throw new Error(`template is missing ${marker}`);
  page = page.replace(marker, frames[index]);
}

if (page.includes("data-art=\"topology\"></div>")) throw new Error("a figure was not injected");
writeFileSync(join(here, "system-architecture.html"), page);
console.log(`wrote ${join(here, "system-architecture.html")}`);
