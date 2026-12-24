// Writes DETAILS of the chosen session and HELP: sections of names, each with
// what it says.
import { part, setHidden } from "./elements.js";

/** @typedef {import("./cells.js").Seg} Seg */
/** @typedef {import("./dom.js").Places} Places */
/** @typedef {import("./elements.js").Elements} Elements */
/** @typedef {import("./view.js").Text} Text */

/** @param {Elements} make @param {string} title @param {string} fieldClass @param {readonly (readonly [readonly Seg[], readonly Seg[]])[]} fields */
function sectionOf({ element, around, holding }, title, fieldClass, fields) {
  const heading = element("h3", "d-title r-subtle bold");
  heading.textContent = title;
  const list = fields.map(([name, value]) => around("div", fieldClass, [holding("dt", "", name), holding("dd", "", value)]));
  return around("section", "d-section", [heading, around("dl", "d-fields", list)]);
}

/** @param {Elements} make @param {Pick<Places, "detailsPane" | "detailsTitle" | "details" | "endActions" | "endOpen" | "endForce">} at */
export function drawDetails(make, at) {
  const title = make.titleIn(at.detailsTitle);
  const sections = make.keeping(at.details);
  /** @param {Text["details"]} text */
  return (text) => {
    setHidden(at.detailsPane, text === null);
    const buttons = text?.buttons;
    setHidden(at.endActions, buttons == null);
    if (buttons) {
      const focused = make.focused() === at.endForce;
      if (at.endOpen.textContent !== buttons.label) at.endOpen.textContent = buttons.label;
      setHidden(at.endForce, !buttons.force);
      if (focused && !buttons.force) at.endOpen.focus({ preventScroll: true });
    }
    title(text?.title);
    sections(
      (text?.sections ?? []).map((section) =>
        part(section.title, section, () =>
          sectionOf(make, section.title, "d-field", section.fields.map(([label, value, role]) => [[[label, "dim"]], [[value, role]]])),
        ),
      ),
    );
  };
}

/** @param {Elements} make @param {Pick<Places, "helpPane" | "helpTitle" | "help">} at */
export function drawHelp(make, at) {
  const title = make.titleIn(at.helpTitle);
  const sections = make.keeping(at.help);
  /** @param {Text["help"]} text */
  return (text) => {
    setHidden(at.helpPane, text === null);
    title(text?.title);
    sections(
      (text?.sections ?? []).map((section) =>
        part(section.title, section.entries, () => sectionOf(make, section.title, "k-field", section.entries.map(([name, says]) => [name, [[says, "text"]]]))),
      ),
    );
  };
}
