use super::*;
use std::path::Path;

/// Grok records a subagent, also one of a subagent, in the folder of the
/// session that its process runs.
#[test]
fn a_subagent_is_below_the_session_whose_folder_records_it() {
    const CHILD: &str = "01a20000-0000-7000-8000-000000000003";
    const LOST: &str = "01a20000-0000-7000-8000-000000000004";
    let f = Fixture::new();
    let elsewhere = f.session(SESSION, Some("Elsewhere"), None);
    let root = f.session(OTHER, Some("Root"), None);
    let child = f.session(CHILD, Some("A title"), Some("permission_prompt"));
    let lost = f.session(LOST, Some("Lost"), None);
    subagent(&root, &child, "explore", "Read the synthetic files");
    session_kind(&root, "headless");
    // Of a session that another process runs.
    subagent(&elsewhere, &lost, "explore", "Not looked at");
    let (cli, other) = (
        f.cli(),
        ProcessInfo {
            key: process(4200, &["grok"]).key,
            ..f.cli()
        },
    );
    let held = [
        (SESSION, other.key),
        (OTHER, cli.key),
        (CHILD, cli.key),
        (LOST, cli.key),
    ];
    let processes = [cli, other];
    let (result, _) = f.pass(&mut GrokCollector::new(), &processes, &held);
    let row = |id: &str| {
        let row = result
            .agents
            .iter()
            .find(|a| a.conversation.session_id == id);
        row.expect(id)
    };
    for root in [SESSION, OTHER].map(row) {
        assert_eq!(root.parent_id, None);
        assert!(root.notes.is_empty(), "{:?}", root.notes);
    }
    let child = row(CHILD);
    assert_eq!(child.parent_id.as_ref(), Some(&row(OTHER).id));
    assert_eq!(child.agent_type.as_deref(), Some("explore"));
    assert_eq!(child.name, "Read the synthetic files");
    assert!(child.notes.is_empty(), "{:?}", child.notes);
    let lost = row(LOST);
    assert_eq!(
        (lost.parent_id.as_ref(), lost.name.as_str()),
        (None, "Lost")
    );
    assert!(
        lost.notes[0].contains("shown as a root"),
        "{:?}",
        lost.notes
    );
    assert_eq!(result.unobserved_parents, std::slice::from_ref(&lost.id));
}

#[test]
fn a_subagent_s_parent_is_the_one_session_that_its_record_names() {
    const CHILD: &str = "01a20000-0000-7000-8000-000000000003";
    type Change = fn(&Path, &Path, &Path);
    let record = |root: &Path| root.join("subagents").join(CHILD).join("meta.json");
    let cases: [(&str, bool, Change); 8] = [
        ("as Grok writes it", true, |_, _, _| ()),
        ("no summary to mark it", true, |_, _, child| {
            fs::write(child.join("summary.json"), "{").unwrap();
        }),
        ("no record", false, |record, _, _| {
            fs::remove_file(record).unwrap()
        }),
        ("another parent", false, |record, _, _| {
            set(record, "parent_session_id", OTHER);
        }),
        ("another child", false, |record, _, _| {
            set(record, "child_session_id", OTHER);
        }),
        ("two parents", false, |_, other, child| {
            subagent(other, child, "explore", "Another task");
        }),
        ("a parent that Grok marks", false, |record, _, _| {
            let root = record.ancestors().nth(3).unwrap();
            set(&root.join("summary.json"), "session_kind", "subagent");
        }),
        (
            "a parent that is recorded itself",
            false,
            |record, other, _| {
                let root = record.ancestors().nth(3).unwrap();
                subagent(other, root, "explore", "Another task");
                fs::write(root.join("summary.json"), "{").unwrap();
            },
        ),
    ];
    for (case, below, change) in cases {
        let f = Fixture::new();
        let root = f.session(SESSION, Some("Root"), None);
        let other = f.session(OTHER, Some("Other"), None);
        let child = f.session(CHILD, Some("A title"), None);
        subagent(&root, &child, "explore", "The task");
        change(&record(&root), &other, &child);
        let cli = f.cli();
        let held = [SESSION, OTHER, CHILD].map(|id| (id, cli.key));
        let (result, _) = f.pass(&mut GrokCollector::new(), &[cli], &held);
        let row = |id: &str| {
            let mut rows = result.agents.iter();
            rows.find(|a| a.conversation.session_id == id).unwrap()
        };
        let child = row(CHILD);
        let told = (
            child.parent_id.as_ref(),
            child.agent_type.as_deref(),
            child.name.as_str(),
        );
        if below {
            assert_eq!(
                told,
                (Some(&row(SESSION).id), Some("explore"), "The task"),
                "{case}"
            );
            assert!(result.unobserved_parents.is_empty(), "{case}");
        } else {
            assert_eq!(told, (None, None, "A title"), "{case}");
            assert!(
                child.notes[0].contains("shown as a root"),
                "{case}: {:?}",
                child.notes
            );
        }
    }
}
