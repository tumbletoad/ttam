//! What PROJECT says: a session's folder, and beside it the Git branch.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// The cells for a folder's name or a branch that is not whole. PROJECT has
/// them for both in its [`columns::PROJECT_MAX`].
const PART_MIN: usize = 9;

/// The folders of the table's rows, each with the branches checked out there.
/// What is shown of a folder never fits another one of them too.
#[derive(Clone, Debug, Default)]
pub(super) struct Folders(BTreeMap<String, BTreeSet<String>>);

impl Folders {
    /// Adds a folder by its [`short_path`].
    pub(super) fn add(&mut self, path: &str, branch: Option<&str>) {
        let branches = self.0.entry(plain(path)).or_default();
        branches.extend(branch.map(clean));
    }

    /// A folder and its branch in at most `width` cells with the space between
    /// them. Where the whole path does not fit beside the branch, the folder
    /// has its name there. Then neither gets less than half for the other: a
    /// worktree's folder can have a long name. A branch that would leave the
    /// folder too few cells to know it is only `…`.
    pub(super) fn text(
        &self,
        path: &str,
        branch: Option<&str>,
        width: usize,
    ) -> (String, Option<String>) {
        let Some(branch) = branch.map(clean) else {
            return (self.alone(path, width), None);
        };
        let name = tw(self.name(path));
        let room = width.saturating_sub(1);
        let cells = room.saturating_sub(name).max(room / 2);
        if let Some(branch) = branch_text(&branch, cells) {
            let room = room - tw(&branch);
            if room >= name.min(PART_MIN)
                && let Some(folder) = self.beside(path, room)
            {
                return (folder, Some(branch));
            }
        }
        (self.alone(path, width.saturating_sub(2)), Some("…".into()))
    }

    /// The fewest cells in which each branch reads as it does in `width`.
    pub(super) fn least(&self, width: usize) -> usize {
        let said = |width| {
            let rows = self.0.iter().flat_map(|(path, branches)| {
                branches
                    .iter()
                    .map(move |branch| self.text(path, Some(branch), width))
            });
            rows.collect::<Vec<_>>()
        };
        let all = said(width);
        let cells = |(folder, branch): &(String, Option<String>)| {
            tw(folder) + branch.as_deref().map_or(0, |branch| 1 + tw(branch))
        };
        let least = all.iter().map(cells).max().unwrap_or(0);
        if said(least) == all { least } else { width }
    }

    /// A path that has `room` cells for itself.
    fn alone(&self, path: &str, room: usize) -> String {
        let cut = cut_path(path, room);
        match self.shared(path, &cut) {
            true => self.beside(path, room).unwrap_or(cut),
            false => cut,
        }
    }

    /// A path in at most `room` cells: whole, or its name, or that cut in its
    /// middle or at its start.
    fn beside(&self, path: &str, room: usize) -> Option<String> {
        let name = self.name(path);
        let (end, _) = take_width_end(name, room.saturating_sub(1));
        let forms = [path.into(), cut_middle(name, room), format!("…{end}")];
        forms
            .into_iter()
            .find(|form| tw(form) <= room && !self.shared(path, form))
    }

    /// The end of a path that no other folder has: its last part, or with
    /// parents where two have the same.
    fn name<'a>(&self, path: &'a str) -> &'a str {
        let path = path.trim_end_matches(['/', '\\']);
        let mut ends = path
            .rmatch_indices(['/', '\\'])
            .map(|(at, _)| &path[at + 1..]);
        ends.find(|end| !self.shared(path, end)).unwrap_or(path)
    }

    /// Whether `text`, with anything in the place of its `…`, is the end of
    /// another folder's path too.
    fn shared(&self, path: &str, text: &str) -> bool {
        let (path, text) = (plain(path), plain(text));
        let (start, end) = match text.split_once('…') {
            Some((start, end)) => (start, Some(end)),
            None => (text.as_str(), None),
        };
        let fits = |part: &str| {
            part.strip_prefix(start)
                .is_some_and(|rest| end.map_or(rest.is_empty(), |end| rest.ends_with(end)))
        };
        self.0.keys().filter(|other| **other != path).any(|other| {
            fits(other)
                || other
                    .match_indices('/')
                    .any(|(at, _)| fits(&other[at + 1..]))
        })
    }
}

/// A path by which two folders are compared: Windows takes both separators.
fn plain(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).replace('\\', "/")
}

/// A branch in at most `width` cells: whole, or its last part, `…/fix-login`,
/// or that cut at its end. In too few cells to know it, nothing.
fn branch_text(branch: &str, width: usize) -> Option<String> {
    let last = match branch.rsplit_once('/') {
        Some((_, last)) => format!("…/{last}"),
        None => branch.to_owned(),
    };
    if tw(branch) <= width {
        Some(branch.to_owned())
    } else if tw(&last) <= width || width >= PART_MIN {
        Some(truncate(&last, width))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders(paths: &[&str]) -> Folders {
        let mut folders = Folders::default();
        for path in paths {
            folders.add(path, None);
        }
        folders
    }

    fn said(folders: &Folders, path: &str, branch: &str, width: usize) -> String {
        let (folder, branch) = folders.text(path, Some(branch), width);
        assert!(tw(&folder) + 1 + tw(branch.as_ref().unwrap()) <= width);
        format!("{folder} {}", branch.unwrap())
    }

    #[test]
    fn a_folder_gives_its_parents_up_for_its_branch() {
        let paths = [
            "~/Dev/api",
            "~/Dev/app/web",
            "~/Dev/firmware",
            "~/Dev/shop/web",
            "~/Dev/shop/web/docs",
            "~/w/project-5a557ee-c1416",
        ];
        let table = folders(&paths);
        for (index, branch, width, shown) in [
            (0, "docs/openapi", 22, "~/Dev/api docs/openapi"),
            (0, "docs/openapi", 21, "api docs/openapi"),
            (0, "docs/openapi", 15, "api …/openapi"),
            (0, "docs/openapi", 11, "~/Dev/api …"),
            (2, "fix/pairing-timeout", 19, "firmware …/pairing…"),
            (4, "main", 19, "docs main"),
            // Two folders with one name.
            (1, "main", 17, "app/web main"),
            (3, "main", 17, "shop/web main"),
            // Neither takes more than half from the other.
            (5, "fix/pairing", 19, "proj…1416 …/pairing"),
            (5, "main", 19, "projec…e-c1416 main"),
        ] {
            assert_eq!(said(&table, paths[index], branch, width), shown, "{width}");
        }
        assert_eq!(table.name("/"), "");
    }

    /// Two folders of a table never read alike in the cells PROJECT has.
    #[test]
    fn a_folder_keeps_what_tells_it_from_another() {
        for (paths, branch, shown) in [
            // The cut leaves what differs: the end, or its start, or both
            // paths have no room for the branch.
            (
                ["~/clientA/service", "~/clientB/service"],
                "main",
                ["…ientA/service main", "…ientB/service main"],
            ),
            (
                ["~/eastern/service", "~/western/service"],
                "main",
                ["easter…service main", "wester…service main"],
            ),
            (
                ["~/clientA/service", "~/clientB/service"],
                "feature/validation",
                ["~/clientA/service …", "~/clientB/service …"],
            ),
            (
                ["~/Projects/clientA/service", "~/Projects/clientB/service"],
                "feature/validation",
                ["clientA/service …", "clientB/service …"],
            ),
            // Windows writes a path with either separator.
            (
                [r"C:\Dev\ops", "C:/Lab/ops"],
                "feature/validation",
                [r"Dev\ops …/validati…", "Lab/ops …/validati…"],
            ),
        ] {
            let table = folders(&paths);
            assert_eq!(paths.map(|path| said(&table, path, branch, 19)), shown);
        }
        // Without a branch too.
        let paths = [
            "~/Projects/clientA/api/service",
            "~/Projects/clientB/api/service",
        ];
        let table = folders(&paths);
        assert_eq!(
            paths.map(|path| table.text(path, None, 22).0),
            ["clientA/api/service", "clientB/api/service"]
        );
        // One folder that is written in two ways is one.
        assert_eq!(
            folders(&[r"C:\Dev\ops", "C:/Dev/ops/"]).name(r"C:\Dev\ops"),
            "ops"
        );
    }
}
