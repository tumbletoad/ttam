//! What PROJECT says: a session's folder, and beside it the Git branch.

use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

/// The cells for a folder's name or a branch that is not whole. PROJECT has
/// them for both in its [`columns::PROJECT_MAX`].
const PART_MIN: usize = 9;

/// The folders of the table's rows. What is shown of one never fits another
/// one of them too.
#[derive(Clone, Debug, Default)]
pub(super) struct Folders {
    /// Each by its path [`from_end`], so the one that ends most like it is
    /// beside it.
    all: BTreeMap<String, Folder>,
}

#[derive(Clone, Debug, Default)]
struct Folder {
    /// Its path made [`plain`].
    path: String,
    /// Those checked out there.
    branches: BTreeSet<String>,
}

impl Folders {
    /// Adds a folder by its [`short_path`].
    pub(super) fn add(&mut self, path: &str, branch: Option<&str>) {
        let folder = self.all.entry(from_end(path)).or_default();
        folder.path = plain(path);
        folder.branches.extend(branch.map(clean));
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
            let rows = self.all.values().flat_map(|folder| {
                let branches = folder.branches.iter();
                branches.map(|branch| self.text(&folder.path, Some(branch), width))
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
        match cut != path && self.shared(path, &cut) {
            true => self.beside(path, room).unwrap_or(cut),
            false => cut,
        }
    }

    /// A path in at most `room` cells: whole, or its name, or that cut in its
    /// middle or at its start.
    fn beside(&self, path: &str, room: usize) -> Option<String> {
        let name = self.name(path);
        if let Some(whole) = [path, name].into_iter().find(|text| tw(text) <= room) {
            return Some(whole.to_owned());
        }
        let (end, _) = take_width_end(name, room.saturating_sub(1));
        let mut cuts = [cut_middle(name, room), format!("…{end}")].into_iter();
        cuts.find(|cut| !self.shared(path, cut))
    }

    /// The end of a path that no other folder has: its last part, or with
    /// parents where two have the same.
    fn name<'a>(&self, path: &'a str) -> &'a str {
        let path = path.trim_end_matches(['/', '\\']);
        let key = from_end(path);
        let own = Bound::Excluded(key.as_str());
        let before = self
            .all
            .range::<str, _>((Bound::Unbounded, own))
            .next_back();
        let after = self.all.range::<str, _>((own, Bound::Unbounded)).next();
        let shared = before.into_iter().chain(after).map(|(other, _)| {
            let parts = key.split_inclusive('/').zip(other.split_inclusive('/'));
            parts.take_while(|(one, two)| one == two).count()
        });
        ends(path).nth(shared.max().unwrap_or(0)).unwrap_or(path)
    }

    /// Whether the end of another folder's path reads as this `cut` too, with
    /// anything in the place of its `…`.
    fn shared(&self, path: &str, cut: &str) -> bool {
        let (path, cut) = (plain(path), plain(cut));
        let Some((start, end)) = cut.split_once('…') else {
            return false;
        };
        let others = self.all.values().map(|folder| &folder.path);
        let others = others.filter(|other| **other != path);
        let mut others = others.filter_map(|other| other.strip_suffix(end));
        others.any(|other| {
            let mut parts = other.match_indices('/').map(|(at, _)| &other[at + 1..]);
            other.starts_with(start) || parts.any(|part| part.starts_with(start))
        })
    }
}

/// The last part of a path, the last two, and so on up to all of it.
fn ends(path: &str) -> impl Iterator<Item = &str> {
    let parts = path.rmatch_indices(['/', '\\']);
    parts
        .map(|(at, _)| &path[at + 1..])
        .chain(std::iter::once(path))
}

/// A path by which two folders are compared: Windows takes both separators.
fn plain(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).replace('\\', "/")
}

/// The parts of a [`plain`] path from its last one on, each with a `/`.
fn from_end(path: &str) -> String {
    let path = plain(path);
    path.rsplit('/').flat_map(|part| [part, "/"]).collect()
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
            (5, "main", 14, "proj…1416 main"),
            // In fewer cells nobody knows it.
            (5, "main", 13, "~/w/p…c1416 …"),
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
