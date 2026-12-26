// HELP: the page's own keys, and the terminal help's states and terms
// (crates/ttam/src/ui/help.rs, Legend), which come with the setup.
import { seg } from "./cells.js";
import { PAGE } from "./selection.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** What an entry explains, and its text. @typedef {readonly [Seg[], string]} Entry */

/** @type {readonly (readonly [string, string])[]} */
const KEYS = [
  ["↑ ↓", "go to the next or previous live session, also in EVENTS, TIMELINE and PAUSES"],
  ["PgUp PgDn", `go ${PAGE} sessions up or down`],
  ["Home End", "go to the first or the last session"],
  ["w", "go to the next session shown waiting, else failed, with its DETAILS; after the last one comes the first"],
  ["Enter Space", "show or hide DETAILS of the session, as a click on its row does. On a live line of EVENTS, TIMELINE or PAUSES go to its session. From there t goes back to the line of TIMELINE, and W to that of PAUSES"],
  ["/", "show the sessions that match words from their name, project, branch, model, effort, state, provider, profile, surface, tool, agent type, liveness, session ID or PID. Try /codex working"],
  ["t", "show or hide TIMELINE: what each session did in the last hour"],
  ["W", "show or hide PAUSES for the last hour. ▼ marks an ended session"],
  ["P", "show or hide PROJECTS. Click a project for its sessions or use ↑ and ↓ then Enter. Repeat on a matching live session to go to AGENTS. WORKED, WROTE and WAITED sort either list. Esc goes back"],
  ["R", "show or hide RESOURCES. CPU and MEM sort the list. Click or use ↑ and ↓ then Enter to select a matching agent. If several share the process, choose one from the list. Esc goes back"],
  ["Esc", "clear the filter, then hide DETAILS; or hide TIMELINE, PAUSES, PROJECTS, RESOURCES or this help while you read it"],
  ["?", "show or hide this help"],
  ["Tab", "go between the accounts of PLAN, the filter, the sessions and the buttons. Enter on an account, or a click, shows its windows, resets and sources"],
];

/**
 * HELP's sections.
 * @param {import("./wire.js").Legend} legend
 * @returns {{ title: string, entries: Entry[] }[]}
 */
export function helpSections(legend) {
  const bold = (/** @type {string} */ text) => [seg(text, "bright", "bold")];
  return [
    { title: "KEYS", entries: KEYS.map(([key, text]) => [bold(key), text]) },
    { title: "STATES", entries: legend.states.map(({ mark, word, role, text }) => [[seg(mark, role, "drawn"), seg(` ${word}`, role)], text]) },
    { title: "TERMS", entries: legend.terms.map(({ term, text }) => [bold(term), text]) },
  ];
}
