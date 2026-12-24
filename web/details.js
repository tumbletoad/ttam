// DETAILS of a chosen row as the terminal writes it (crates/ttam/src/ui/session.rs,
// detail_sections, and timeline.rs, details): its identity, its activity, its
// resources and usage, and its last hour, each a list of labelled values in a role.
import { age, bytes, clean, contextShare, cpuText, groupedDigits, outTokens, plural, seg, shortPath, surfaceText, takeWidth, tokens, toolLabel, trim, truncate, width } from "./cells.js";
import { SHOWN, stateText } from "./agents.js";
import { lastHour } from "./timeline.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./agents.js").Table} Table */
/** @typedef {import("./wire.js").Agent} Agent */

/** A field: its label, its value and the value's role. @typedef {readonly [string, string, string]} Field */
/** @typedef {{ title: string, fields: Field[] }} Section */

/** @param {ReadonlyMap<string, number>} roots @param {import("./wire.js").ProcessKey} key */
const threadsOf = (roots, key) => roots.get(`${key.pid}:${key.started}`) ?? 0;

/** @param {Agent} agent */
export const offersEnd = (agent) => agent.actions.includes("end");

/** A session ID cut to eight cells. @param {string} id */
function sessionShort(id) {
  const text = clean(trim(id));
  return width(text) > 12 ? `${takeWidth(text, 8).text}…` : text;
}

/**
 * The chosen row's sections.
 * @param {Table} table
 * @param {number} index The row's index in the snapshot.
 * @param {{ home: string | null, quiet_after_ms: number }} setup
 * @param {number} atMs
 * @returns {Section[]}
 */
export function detailSections(table, index, setup, atMs) {
  const { snapshot } = table;
  const agent = /** @type {Agent} */ (snapshot.agents[index]);
  /** @param {number} at */
  const ago = (at) => `${age(Math.max(atMs - at, 0))} ago`;
  /** @type {Field[]} */
  const identity = [];
  if (agent.agent_type !== null) identity.push(["type", clean(agent.agent_type), "text"]);
  // A liveness this page does not know stays unknown.
  identity.push(
    agent.liveness === "confirmed"
      ? ["liveness", "verified · exact live process identity", "text"]
      : agent.liveness === "reported"
        ? ["liveness", "reported by the provider · parent process verified", "text"]
        : ["liveness", "—", "shade"],
  );
  const threads = threadsOf(table.hostRoots, agent.owner);
  const owned = table.owned(index);
  const pid =
    owned.kind === "own"
      ? String(agent.owner.pid)
      : owned.kind === "hosted"
        ? `${owned.host.pid} · shared by ${plural(threads, "thread", "threads")}`
        : `${agent.owner.pid} · in parent process`;
  identity.push(["pid", offersEnd(agent) ? pid : `${pid} · cannot end`, "text"]);
  identity.push(["session", sessionShort(agent.conversation.session_id), "text"]);
  identity.push(["version", agent.version === null ? "—" : clean(agent.version), "text"]);
  const surface = surfaceText(agent.surface) ?? "—";
  identity.push(["surface", agent.surface_source !== null && agent.surface !== null ? `${surface} · ${clean(agent.surface_source)}` : surface, "text"]);
  identity.push(["uptime", agent.started_at_ms === null ? "—" : age(Math.max(atMs - agent.started_at_ms, 0)), "text"]);
  identity.push(["evidence", clean(agent.evidence), "subtle"]);

  const shown = /** @type {import("./agents.js").Shown} */ (table.shown[index]);
  const { role } = SHOWN[shown];
  /** @type {Field[]} */
  const activity = [["state", shown === "quiet" ? `quiet · reported ${agent.activity} with no activity for ${Math.round(setup.quiet_after_ms / 60_000)} min` : stateText(shown, agent, atMs), role]];
  activity.push(["source", clean(agent.activity_source), "subtle"]);
  const { last_activity_ms: at, last_tool: tool } = agent;
  activity.push(["last", at !== null && tool !== null ? `${ago(at)} · ${toolLabel(tool)}` : at !== null ? ago(at) : tool !== null ? toolLabel(tool) : "—", table.silent[index] === true ? "orange" : "text"]);
  activity.push(agent.model === null ? ["model", "—", "shade"] : ["model", clean(agent.model), "accent"]);
  activity.push(["effort", agent.effort === null ? "—" : clean(agent.effort), "text"]);
  activity.push(["project", agent.project === null ? "—" : shortPath(agent.project, setup.home), "subtle"]);
  if (agent.branch !== null) activity.push(["branch", clean(agent.branch), "purple"]);
  if (agent.worktree_of !== null) activity.push(["worktree", `of ${shortPath(agent.worktree_of, setup.home)}`, "subtle"]);
  const parent = agent.parent_row_id === null ? undefined : snapshot.agents.find((a) => a.row_id === agent.parent_row_id);
  if (parent !== undefined) activity.push(["parent", clean(parent.name), "text"]);

  /** @type {Field[]} */
  const resources = [];
  if (owned.kind === "own") {
    resources.push(owned.resource === null ? ["cpu/mem", "— · not measured", "shade"] : ["cpu/mem", `${cpuText(owned.resource.cpu_percent)} · ${bytes(owned.resource.rss_bytes)}`, "text"]);
  } else if (owned.kind === "hosted") {
    const host = table.resources.get(`${owned.host.pid}:${owned.host.started}`);
    const numbers = host === undefined ? "" : ` · ${cpuText(host.cpu_percent)} · ${bytes(host.rss_bytes)}`;
    resources.push(["cpu/mem", `host ${owned.host.pid}${numbers} · counted once for ${plural(threads, "thread", "threads")}`, "text"]);
  } else resources.push(["cpu/mem", "counted on the parent process", "subtle"]);
  const { usage } = agent;
  const capacity = usage.context_capacity !== null && usage.context_capacity > 0 ? usage.context_capacity : null;
  const used = usage.context_tokens;
  let limit = capacity === null ? null : tokens(capacity);
  let context;
  if (used !== null && capacity !== null) {
    let value = tokens(used);
    if (used !== capacity && value === limit) {
      value = groupedDigits(String(used));
      limit = groupedDigits(String(capacity));
    }
    context = `${value} of ${limit} (${contextShare(used, capacity, "full")})`;
  } else if (used !== null) context = `${tokens(used)} · window unknown`;
  else context = agent.shared_with !== null ? "accounted to the writing process" : "unknown";
  if (usage.context_source !== null) context += ` · ${clean(usage.context_source)}`;
  if (usage.context_observed_at_ms !== null) context += ` · ${ago(usage.context_observed_at_ms)}`;
  resources.push(["context", context, "text"]);
  if (limit !== null) resources.push(["window", `${limit} · ${usage.context_capacity_source === null ? "source not recorded" : clean(usage.context_capacity_source)}`, "text"]);
  else if (used !== null) resources.push(["window", "unknown · no measured or documented capacity, so no %", "subtle"]);
  resources.push(usage.output_since_start === null ? ["output", "—", "shade"] : ["output", `${outTokens(usage.output_since_start)} since TTAM started`, "green"]);
  if (usage.stored_total_tokens !== null) resources.push(["stored", `${tokens(usage.stored_total_tokens)} tokens · historical total, not context`, "subtle"]);
  if (usage.source !== null) resources.push(["usage", clean(usage.source), "dim"]);
  if (agent.shared_with !== null) resources.push(["shared", `conversation written by PID ${agent.shared_with.pid}`, "subtle"]);
  for (const note of agent.notes.slice(0, 8)) resources.push(["note", clean(note), "subtle"]);
  return [
    { title: "IDENTITY", fields: identity },
    { title: "ACTIVITY", fields: activity },
    { title: "RESOURCES AND USAGE", fields: resources },
    lastHour(table, index),
  ];
}

/** DETAILS' title: the pane and the row's name. @param {Agent} agent @returns {Seg[]} */
export const detailsTitle = (agent) => [seg("DETAILS", "subtle", "bold"), seg(` · ${truncate(clean(agent.name), 40)}`, "dim")];
