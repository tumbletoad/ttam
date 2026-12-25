// Writes PLAN: a block per account, each open to its account's details or closed.
import { providerRole } from "./agents.js";
import { fixed, part, setAttribute, setData, setHidden } from "./elements.js";
import { REACHED } from "./plan.js";
import { goOn } from "./selection.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./plan.js").Block} Block */
/** @typedef {import("./elements.js").Child} Child */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./view.js").Text} Text */

/** @param {Elements} make @param {Pick<import("./dom.js").Places, "planPane" | "plan">} at */
export function drawPlan({ focused, keeping, element, span, around, holding }, at) {
  const fill = keeping(at.plan);
  /** @param {readonly string[]} homes */
  const newBlock = (homes) => {
    const [node, head, details] = [element("article", "block"), element("button", "b-head"), element("div", "b-details")];
    return { node, head, homes, details, lines: keeping(node), parts: keeping(head), facts: keeping(details) };
  };
  /** @type {Map<string, ReturnType<typeof newBlock>>} */
  let blocks = new Map();

  /**
   * A block head's parts: the names and plan, the state, and the mark of
   * whether the block is open.
   * @param {Block} block @param {boolean} open @returns {Child[]}
   */
  function headParts(block, open) {
    const role = providerRole(block.provider);
    const [first, ...others] = block.names;
    /** @type {Seg[]} */
    const names = [["▍", role, "drawn"], [first ?? "", role, "bold"]];
    if (others.length > 0) names.push([` + ${others.join(" + ")}`, role]);
    if (block.plan !== null) names.push([`  ${block.plan}`, "subtle"]);
    return [
      part("names", names, () => holding("span", "b-names", names)),
      part("state", [block.asking, block.state, open], () => {
        const asking = block.asking ? /** @type {Seg} */ (["◌ ", "dim", "drawn"]) : /** @type {Seg} */ (["  "]);
        return holding("span", "b-state", [asking, ...block.state, [open ? " ▾" : " ▸", "dim", "drawn"]]);
      }),
    ];
  }

  /**
   * Lines of the terminal's `U` panel: a label column, and a line of its own
   * where a line has no label.
   * @param {readonly Block["details"][number][]} lines @returns {Child[]}
   */
  const factsOf = (lines) =>
    lines.map(([label, segs], index) =>
      part(String(index), [label, segs], () => {
        if (label === null) return holding("div", "b-line", segs);
        return around("div", "b-field", [holding("span", "b-key", [[label, "dim"]]), holding("span", "b-value", segs)]);
      }),
    );

  /**
   * A block's lines after its head, each with how to make it: a line per
   * limit, the account's own reached limit, its extras and its reason.
   * @param {Block} block @returns {Child[]}
   */
  function blockLines(block) {
    const { own, extras, reason } = block;
    const lines = block.lines.map((limit, index) =>
      part(`limit ${index}`, limit, () => {
        const label = holding("span", "b-label", [[limit.label, "subtle"]]);
        if (limit.title !== null) label.title = limit.title;
        // Its space keeps the two words apart, also where they are read or copied.
        const out = limit.out === null ? [] : [holding("span", "b-out", [[` out in ${limit.out}`, "yellow"]])];
        return around("div", "b-limit", [span(limit.mark), around("span", "b-slot", [label, ...out]), holding("span", "b-figure", limit.figure)]);
      }),
    );
    if (own !== null) lines.push(part("own", own, () => holding("div", "b-limit b-own", [REACHED, [own, "red", "bold"]])));
    if (extras.length > 0) {
      const make = () => around("div", "b-extras", extras.map((item) => holding("span", "b-item", item)));
      lines.push(part("extras", extras, make));
    }
    if (reason !== null) lines.push(part("reason", reason, () => holding("div", "b-reason", [[reason, "dim"]])));
    return lines;
  }

  /**
   * PLAN's blocks. A block's head is a button that keeps its element, and so
   * the keyboard's focus, while what it says changes; an open block ends
   * with its account's details and whether live usage is on, which also
   * stands where there is no account.
   * @param {NonNullable<Text["plan"]>} pane @param {ReadonlySet<string>} open
   */
  function writeBlocks(pane, open) {
    /** @type {typeof blocks} */
    const next = new Map();
    /** @type {Block["details"][number]} */
    const live = ["live", [[pane.live, "dim"]]];
    const children = pane.blocks.map((block) => {
      const { key } = block;
      const kept = blocks.get(key) ?? newBlock(block.homes);
      const shown = open.has(key);
      setData(kept.node, "block", key);
      const label = `${block.names.join(" + ")}${block.plan === null ? "" : `, ${block.plan}`}: ${block.asking ? "refreshing, " : ""}${block.spoken}`;
      setAttribute(kept.head, "aria-label", label);
      setAttribute(kept.head, "aria-expanded", String(shown));
      kept.parts(headParts(block, shown));
      if (shown) kept.facts(factsOf([...block.details, live]));
      kept.lines([fixed("head", kept.head), ...blockLines(block), ...(shown ? [fixed("details", kept.details)] : [])]);
      next.set(key, kept);
      return fixed(key, kept.node);
    });
    if (children.length === 0) {
      const facts = factsOf([[null, [["No usage readings.", "dim"]]], live]);
      children.push(part("none", pane.live, () => around("div", "b-details b-none", facts.map((line) => line.make()))));
    }
    const focus = focused();
    fill(children);
    const back = focus === focused() ? null : remember(focus);
    blocks = next;
    back?.()?.focus({ preventScroll: true });
  }

  /** A reading can join two homes into one block or split it in two.
   * Keep the keyboard with a home, even when the block's key has changed.
   * @param {Element | null} focus
   */
  function remember(focus) {
    const was = [...blocks].find(([, block]) => block.head === focus);
    if (!was) return null;
    const [key, { homes }] = was;
    const before = [...blocks.keys()];
    return () => {
      for (const block of blocks.values()) {
        if (block.homes.some((id) => homes.includes(id))) return block.head;
      }
      const target = goOn(key, before, [...blocks.keys()]);
      return target === null ? null : blocks.get(target)?.head;
    };
  }

  return {
    remember,
    /** @param {Text["plan"]} pane @param {ReadonlySet<string>} open */
    show(pane, open) {
      setHidden(at.planPane, pane === null);
      if (pane !== null) writeBlocks(pane, open);
    },
  };
}
