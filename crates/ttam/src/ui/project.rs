//! What PROJECT says: a session's folder, and beside it the Git branch.

use super::{
    ViewContext,
    text::{
        Seg, clean, cut_middle, cut_path, project_of, seg, short_path, take_width_end, truncate, tw,
    },
};
use ratatui::style::Style;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};
use ttam_core::model::Agent;

/// The cells for a folder's name or a branch that is not whole. PROJECT has
/// them for both in its [`super::columns::PROJECT_MAX`].
const PART_MIN: usize = 9;

/// The folders of a table's rows, and the repositories of those that are
/// worktrees. What is shown of one that PROJECT names never fits another one
/// of those too. A worktree goes by its repository only where what is shown
/// of its branch fits no other branch of that, and else by its own folder.
/// Then what is shown of that fits none of all these folders, so the others
/// need not differ from it.
#[derive(Clone, Debug, Default)]
pub(super) struct Folders {
    /// Each by its path [`from_end`], so the one that ends most like it is
    /// beside it.
    all: BTreeMap<String, Folder>,
    /// The [`paths`] and the branch of each row that has one.
    rows: BTreeSet<([String; 2], String)>,
}

#[derive(Clone, Debug, Default)]
struct Folder {
    /// Its path made [`plain()`].
    path: String,
    /// PROJECT names it, rather than the repository it is of.
    named: bool,
    /// Those checked out there.
    branches: BTreeSet<String>,
}

/// What PROJECT names and the folder a session runs in, which are two for a
/// worktree, each by its [`short_path`].
pub(super) fn paths(agent: &Agent, ctx: &ViewContext) -> Option<[String; 2]> {
    let own = agent.project.as_deref()?;
    let named = project_of(agent)?;
    let short = |path| short_path(path, ctx.home.as_deref(), usize::MAX);
    let path = short(named);
    let folder = if own == named {
        path.clone()
    } else {
        short(own)
    };
    Some([path, folder])
}

impl Folders {
    /// Adds the [`paths`] of a session.
    pub(super) fn add(&mut self, agent: &Agent, ctx: &ViewContext) {
        if let Some(paths) = paths(agent, ctx) {
            self.put(paths, agent.branch.as_deref());
        }
    }

    /// Adds a folder whose branch is left out.
    pub(super) fn add_folder(&mut self, path: &str, ctx: &ViewContext) {
        let path = short_path(path, ctx.home.as_deref(), usize::MAX);
        self.put([path.clone(), path], None);
    }

    /// A folder without a branch in at most `width` cells.
    pub(super) fn folder(&self, path: &str, width: usize, ctx: &ViewContext) -> String {
        self.alone(&short_path(path, ctx.home.as_deref(), usize::MAX), width)
    }

    /// Adds a row by its already shortened [`paths`].
    pub(super) fn put(&mut self, paths: [String; 2], branch: Option<&str>) {
        let branch = branch.map(clean);
        let mut insert = |path: &str, named| {
            let folder = self.all.entry(from_end(path)).or_default();
            folder.path = plain(path);
            folder.named |= named;
            folder.branches.extend(branch.clone());
        };
        let [named, own] = &paths;
        insert(named, true);
        if own != named {
            insert(own, false);
        }
        self.rows.extend(branch.map(|branch| (paths, branch)));
    }

    /// What PROJECT says of a session, with the styles of its folder and its
    /// branch.
    pub(super) fn segs(
        &self,
        agent: &Agent,
        width: usize,
        ctx: &ViewContext,
        [folder, branch]: [Style; 2],
    ) -> Option<Vec<Seg>> {
        let paths = paths(agent, ctx)?;
        let paths = paths.each_ref().map(String::as_str);
        let (path, on) = self.text(paths, agent.branch.as_deref(), width);
        let mut segs = vec![seg(path, folder)];
        if let Some(on) = on {
            segs.extend([seg(" ", Style::default()), seg(on, branch)]);
        }
        Some(segs)
    }

    /// A folder and its branch in at most `width` cells with the space between
    /// them. Without room to tell both, the branch is only `…`. That tells no
    /// worktree from another of its repository, so it goes by its own folder.
    fn text(
        &self,
        [named, own]: [&str; 2],
        branch: Option<&str>,
        width: usize,
    ) -> (String, Option<String>) {
        let Some(branch) = branch.map(clean) else {
            return (self.alone(named, width), None);
        };
        if let Some(both) = self.both(named, &branch, width) {
            return both;
        }
        let several = |folder: &Folder| folder.branches.len() > 1;
        let mut path = named;
        if own != named && self.all.get(&from_end(named)).is_some_and(several) {
            if let Some(both) = self.both(own, &branch, width) {
                return both;
            }
            path = own;
        }
        (self.alone(path, width.saturating_sub(2)), Some("…".into()))
    }

    /// A folder and its branch. Where the whole path does not fit beside the
    /// branch, the folder has its name there. Then neither gets less than half
    /// for the other: a worktree's folder can have a long name. Nothing where
    /// either has too few cells to know it.
    fn both(&self, path: &str, branch: &str, width: usize) -> Option<(String, Option<String>)> {
        let name = tw(self.name(path));
        let room = width.saturating_sub(1);
        let branch = self.branch(path, branch, room.saturating_sub(name).max(room / 2))?;
        let room = room - tw(&branch);
        let folder = self
            .beside(path, room)
            .filter(|_| room >= name.min(PART_MIN))?;
        Some((folder, Some(branch)))
    }

    /// The fewest cells in which each branch reads as it does in `width`.
    pub(super) fn least(&self, width: usize) -> usize {
        let said = |width| {
            self.rows.iter().map(move |(paths, branch)| {
                let paths = paths.each_ref().map(String::as_str);
                self.text(paths, Some(branch), width)
            })
        };
        let all: Vec<_> = said(width).collect();
        let cells = |(folder, branch): &(String, Option<String>)| {
            tw(folder) + branch.as_deref().map_or(0, |branch| 1 + tw(branch))
        };
        let least = all.iter().map(cells).max().unwrap_or(0);
        if least == width || said(least).eq(all) {
            least
        } else {
            width
        }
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
        cuts(name, room)
            .into_iter()
            .find(|cut| !self.shared(path, cut))
    }

    /// A folder's branch in at most `width` cells: whole, or its last part,
    /// `…/fix-login`, or that cut at its end. Where another branch of the
    /// folder reads so too, it is cut in its middle or at its start. Nothing
    /// in too few cells to know it, or where each cut fits another branch.
    fn branch(&self, path: &str, branch: &str, width: usize) -> Option<String> {
        if tw(branch) <= width {
            return Some(branch.to_owned());
        }
        let last = match branch.rsplit_once('/') {
            Some((_, last)) => format!("…/{last}"),
            None => branch.to_owned(),
        };
        if tw(&last) > width && width < PART_MIN {
            return None;
        }
        let last = truncate(&last, width);
        let folder = self.all.get(&from_end(path));
        let shared = |cut: &str| {
            let mut others = folder.iter().flat_map(|folder| &folder.branches);
            others.any(|other| other != branch && reads_as(other, cut))
        };
        if !shared(&last) {
            return Some(last);
        }
        cuts(branch, width).into_iter().find(|cut| !shared(cut))
    }

    /// Whether what is shown of the folder of this key must not fit another.
    fn rivals(&self, key: &str) -> impl Fn(&(&String, &Folder)) -> bool + use<> {
        let named = self.all.get(key).is_some_and(|folder| folder.named);
        move |(_, other)| other.named || !named
    }

    /// The end of a path that no other folder has: its last part, or with
    /// parents where two have the same.
    fn name<'a>(&self, path: &'a str) -> &'a str {
        let path = path.trim_end_matches(['/', '\\']);
        let key = from_end(path);
        let own = Bound::Excluded(key.as_str());
        let rival = self.rivals(&key);
        let mut before = self.all.range::<str, _>((Bound::Unbounded, own));
        let mut after = self.all.range::<str, _>((own, Bound::Unbounded));
        let nearest = [before.rfind(&rival), after.find(&rival)];
        let shared = nearest.iter().flatten().map(|(other, _)| {
            let parts = key.split_inclusive('/').zip(other.split_inclusive('/'));
            parts.take_while(|(one, two)| one == two).count()
        });
        ends(path).nth(shared.max().unwrap_or(0)).unwrap_or(path)
    }

    /// Whether the end of another folder's path reads as this `cut` too, with
    /// anything in the place of its `…`.
    fn shared(&self, path: &str, cut: &str) -> bool {
        let (key, cut) = (from_end(path), plain(cut));
        let Some((start, end)) = cut.split_once('…') else {
            return false;
        };
        let others = self.all.iter().filter(self.rivals(&key));
        let others = others.filter(|(other, _)| **other != key);
        let others = others.map(|(_, folder)| &folder.path);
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

/// A path by which two folders are compared: Windows takes both separators,
/// and a drive in either case.
pub(super) fn plain(path: &str) -> String {
    let mut path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    if path.as_bytes().get(1) == Some(&b':') {
        path[..1].make_ascii_uppercase();
    }
    path
}

/// The parts of a [`plain()`] path from its last one on, each with a `/`.
fn from_end(path: &str) -> String {
    let path = plain(path);
    path.rsplit('/').flat_map(|part| [part, "/"]).collect()
}

/// A text too long for `width` cells, without its middle and without its
/// start.
fn cuts(text: &str, width: usize) -> [String; 2] {
    let (end, _) = take_width_end(text, width.saturating_sub(1));
    [cut_middle(text, width), format!("…{end}")]
}

/// Whether a text reads as this `cut` too, with anything in the place of its
/// one or two `…`.
fn reads_as(text: &str, cut: &str) -> bool {
    let Some((start, rest)) = cut.split_once('…') else {
        return false;
    };
    let (middle, end) = rest.rsplit_once('…').unwrap_or(("", rest));
    let left = text.strip_prefix(start).and_then(|t| t.strip_suffix(end));
    left.is_some_and(|left| left.contains(middle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders(paths: &[&str]) -> Folders {
        let mut folders = Folders::default();
        for path in paths {
            folders.put([path.to_string(), path.to_string()], None);
        }
        folders
    }

    fn said(folders: &Folders, path: &str, branch: &str, width: usize) -> String {
        let (folder, branch) = folders.text([path; 2], Some(branch), width);
        assert!(tw(&folder) + 1 + tw(branch.as_ref().unwrap()) <= width);
        format!("{folder} {}", branch.unwrap())
    }

    #[test]
    fn one_spare_cell_can_keep_a_branch_visible() {
        let mut table = Folders::default();
        table.put(["~/api"; 2].map(str::to_owned), Some("main"));
        assert_eq!(table.least(19), 10);

        let path = "~/dev/warehouse";
        let branch = "release候補";
        table.put([path; 2].map(str::to_owned), Some(branch));
        // The next character needs two cells. Giving up the spare one would
        // leave too little room to show a shortened branch at all.
        assert_eq!(said(&table, path, branch, 19), "warehouse release…");
        assert_eq!(said(&table, path, branch, 18), "~/dev/warehouse …");
        assert_eq!(table.least(19), 19);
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

    /// Worktrees of a repository are told apart by their branches alone.
    #[test]
    fn a_branch_keeps_what_tells_it_from_another_of_its_folder() {
        for (branches, shown) in [
            // Their last parts do.
            (
                ["feature/wide-layout", "fix/row-alignment"],
                ["ttam …/wide-layout", "ttam …/row-alignme…"],
            ),
            // They are the same, or the same as far as they fit.
            (
                ["feature/login-page", "bugfix/login-page"],
                ["ttam featur…in-page", "ttam bugfix…in-page"],
            ),
            (
                ["worktree-bright-fox", "worktree-bright-owl"],
                ["ttam worktr…ght-fox", "ttam worktr…ght-owl"],
            ),
            // Only what the cut would leave out differs.
            (
                [
                    "fix/authentication-old-login-page",
                    "fix/authentication-new-login-page",
                ],
                ["ttam …ld-login-page", "ttam …ew-login-page"],
            ),
        ] {
            let mut table = Folders::default();
            for branch in branches {
                table.put(["~/Projects/ttam"; 2].map(str::to_owned), Some(branch));
            }
            let said = branches.map(|branch| said(&table, "~/Projects/ttam", branch, 19));
            assert_eq!(said, shown);
        }
    }

    /// A worktree has the name of its repository where its branch can be told
    /// beside it, and else its own.
    #[test]
    fn no_two_worktrees_read_alike() {
        let branches = [
            "main",
            "feature/web/checkout/validation",
            "feature/web/checkout/summary",
            "feature/api/checkout/validation",
            "feature/api/checkout/summary",
            "feature/login-page",
            "bugfix/login-page",
            "worktree-bright-running-fox",
            "worktree-quiet-river",
        ];
        let sets = (0..1 << branches.len()).map(|set: usize| {
            let some = branches.iter().enumerate();
            some.filter(move |(n, _)| set >> n & 1 == 1)
        });
        let sets: Vec<Vec<_>> = sets.map(Iterator::collect).collect();
        for (repository, others) in [
            ("~/w/x", &[][..]),
            ("~/Dev/service", &["~/jobs/service"]),
            // What is cut from its name fits the folder in it too.
            (
                "~/Projects/storefront",
                &["~/Projects/storefront/storefront"],
            ),
        ] {
            let name = repository.rsplit('/').next().unwrap();
            for own in [
                "~/jobs/run@",
                "~/.t3/worktrees/shop/t3-5e1f0c2d@",
                "~/.codex/worktrees/a82@/$",
            ] {
                for set in sets.iter().filter(|set| (2..=3).contains(&set.len())) {
                    let mut table = folders(others);
                    let mut rows = Vec::new();
                    for &(n, branch) in set {
                        // The first is the main checkout.
                        let own = match n {
                            0 => repository.to_owned(),
                            n => own.replace('@', &n.to_string()).replace('$', name),
                        };
                        table.put([repository.to_owned(), own.clone()], Some(branch));
                        rows.push((own, *branch));
                    }
                    for width in 12..=60 {
                        let said = rows.iter().map(|(own, branch)| {
                            let said = table.text([repository, own], Some(branch), width);
                            assert!(tw(&said.0) + 1 + tw(said.1.as_ref().unwrap()) <= width);
                            said
                        });
                        let said: BTreeSet<_> = said.collect();
                        assert_eq!(said.len(), rows.len(), "{width}: {said:#?}");
                    }
                }
            }
        }
        let mut table = Folders::default();
        let repository = "~/Projects/storefront";
        let mut said = |own, branch, width| {
            table.put([repository, own].map(str::to_owned), Some(branch));
            table.text([repository, own], Some(branch), width).0
        };
        assert_eq!(said("~/jobs/a", "feature/web", 14), "…/storefront");
        // Another one of the repository, whose branch does not fit either.
        assert_eq!(said("~/jobs/b", "feature/api", 14), "b");
        assert_eq!(said("~/jobs/b", "feature/api", 19), "storefront");
    }

    /// The own folder of a worktree does not count against the name of its
    /// repository, also where both end alike. Another folder of that name
    /// still does.
    #[test]
    fn a_worktrees_folder_takes_nothing_from_its_repository() {
        for (repository, own, branch) in [
            (
                "~/Projects/ttam",
                "~/.codex/worktrees/a823/ttam",
                "feature/wide-layout",
            ),
            (
                "~/Projects/ttam/crates/core",
                "~/.t3/worktrees/ttam/t3-5e1f0c2d/crates/core",
                "release/1.2",
            ),
        ] {
            // The first one stands between the two by its end.
            let namesake = repository.replace("Projects", "work");
            for others in [&[][..], &[namesake.as_str()]] {
                let [with, without] = [own, repository].map(|own| {
                    let mut table = folders(others);
                    table.put([repository, own].map(str::to_owned), Some(branch));
                    let said = (12..=60).map(|n| table.text([repository, own], Some(branch), n));
                    (said.collect::<Vec<_>>(), table.least(19))
                });
                assert_eq!(with, without);
            }
        }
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
            paths.map(|path| table.text([path; 2], None, 22).0),
            ["clientA/api/service", "clientB/api/service"]
        );
        // One folder that is written in three ways is one.
        let table = folders(&[r"C:\Dev\ops", "C:/Dev/ops/", r"c:\Dev\ops"]);
        assert_eq!(table.name(r"C:\Dev\ops"), "ops");
    }
}
