// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)
#![cfg(feature = "dispose")]

mod common;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use common::examples;
use fileroom::conventions::{Date, Identifier, Instant};
use fileroom::dispose::certificate::{self, Facts};
use fileroom::dispose::eligibility::{evaluate, Context, Evaluation, Outcome, Reason};
use fileroom::dispose::{dispose, recover, Plan, Recovery, Run};
use fileroom::location::Mounts;
use fileroom::records::{self, Agent, Reading, Record, Table};
use fileroom::register::{Manifest, Outcome as Done, Register};
use fileroom::schedule::{Schedule, Store};
use fileroom::settings::{OperatorIdentity, Settings};
use fileroom::slpc::toml_edit::DocumentMut;
use fileroom::{Error, Refusal};

const SCHEDULE: &str = "\
GRS ID,Record Title,Classification (General),Legal Citation,Disposition,Retention (Years),Retention Type,Event Type (General),Longer Retention Authorized?,Deviations Allowed?,Disposition Authority,Superseded by,Last Updated,Comments
T-3,Three-year records,Test,,Temporary,3,Creation_Age,,Yes,Yes,,,,
T-1,One-year records after final action,Test,,Temporary,1,Event_Age,Final action,Yes,Yes,,,,
P-1,Permanent records,Test,,Permanent,N/A,N/A,N/A,N/A,Yes,,,,
";

const MATTER: &str = "01927d01-4c2e-7a3b-8d5f-1e2a3b4c5d6e";

fn date(s: &str) -> Date {
    Date::parse(s).unwrap()
}

fn record(created: &str, series: &[(&str, Option<&str>)], held: bool) -> Record {
    let mut text = format!(
        "slipcase_version = \"1.1\"\n[content]\nfile = \"a.pdf\"\n[records]\n\
         profile = \"https://slipcaseformat.org/profiles/records\"\nprofile_version = \"1.0\"\n\
         kind = \"record\"\nid = \"01927c3e-8b2a-7d41-9f3c-2a6e5b1c4d7f\"\ncreated = {created}\n\
         captured = 2024-02-03T15:04:11Z\nmime_type = \"application/pdf\"\nsize = 1\nessential = false\n\
         events_head = \"5ef7f6dc1a3b9738fe6d1ee0d46d195cfb9ac38d10520a7b5562c7cd6b53776f\"\n\
         captured_by = {{ email = \"a@example.com\", id = \"a\" }}\n\
         custodian = {{ email = \"a@example.com\", id = \"a\" }}\n\
         fixity = {{ content_sha256 = \"1636f03d3b129195cadf3bfbe7403e6f58eb0f2ec47556bde4aed504f7c67332\" }}\n"
    );
    if series.is_empty() {
        text.push_str("series = []\n");
    }
    for (code, trigger) in series {
        text.push_str(&format!("[[records.series]]\ncode = \"{code}\"\n"));
        if let Some(t) = trigger {
            text.push_str(&format!("trigger = {t}\n"));
        }
    }
    if held {
        text.push_str(&format!(
            "[[records.holds]]\nmatter = \"{MATTER}\"\ntype = \"legal\"\napplied = 2026-03-12\n"
        ));
    }
    let doc: DocumentMut = text.parse().unwrap();
    match records::read(&doc) {
        Reading::Table(Table::Record(r)) => r,
        _ => panic!("not a record:\n{text}"),
    }
}

struct Fixture {
    schedule: Schedule,
    settings: Settings,
}

impl Fixture {
    fn new() -> Self {
        Self {
            schedule: Schedule::parse(SCHEDULE.as_bytes()).unwrap(),
            settings: Settings::parse("organization = \"Test\"\nfiscal_year_start_month = 10\n")
                .unwrap(),
        }
    }

    fn at(&self, r: &Record, unapplied: &[Identifier], as_of: Date) -> Evaluation {
        evaluate(
            r,
            &[],
            unapplied,
            Context {
                schedule: &self.schedule,
                schedule_version: "v",
                settings: &self.settings,
                as_of,
            },
        )
    }
}

fn days(from: &str, to: &str) -> impl Iterator<Item = Date> {
    let (from, to) = (date(from), date(to));
    (0..)
        .map(move |n| fileroom::dates::add_days(from, n))
        .take_while(move |d| *d <= to)
}

#[test]
fn a_record_becomes_eligible_on_the_day_its_period_ends_and_not_before() {
    let f = Fixture::new();
    let r = record("2024-01-17", &[("T-3", None)], false);
    let before = f.at(&r, &[], date("2027-01-16"));
    assert_eq!(before.outcome, Outcome::NotEligible);
    assert_eq!(
        before.reasons,
        vec![Reason::PeriodNotElapsed(vec![(
            "T-3".into(),
            date("2027-01-17")
        )])]
    );
    assert_eq!(before.earliest, Some(date("2027-01-17")));
    assert_eq!(f.at(&r, &[], date("2027-01-17")).outcome, Outcome::Eligible);
    assert_eq!(f.at(&r, &[], date("2027-01-18")).outcome, Outcome::Eligible);
}

#[test]
fn every_day_up_to_the_due_date_is_not_eligible_and_every_day_from_it_is() {
    let f = Fixture::new();
    for created in ["2024-02-29", "2023-12-31", "2024-03-01"] {
        let r = record(created, &[("T-3", None)], false);
        let due = f.at(&r, &[], date(created)).earliest.unwrap();
        assert!(due > date(created));
        for day in days(created, "2028-12-31") {
            let eligible = f.at(&r, &[], day).outcome == Outcome::Eligible;
            assert_eq!(
                eligible,
                day >= due,
                "created {created}, due {due}, as of {day}"
            );
        }
    }
}

#[test]
fn an_event_series_waits_for_its_trigger_and_counts_from_it() {
    let f = Fixture::new();
    let waiting = record("2020-01-01", &[("T-1", None)], false);
    let e = f.at(&waiting, &[], date("2099-01-01"));
    assert_eq!(e.outcome, Outcome::NotEligible);
    assert_eq!(e.reasons, vec![Reason::AwaitingEvent(vec!["T-1".into()])]);
    assert_eq!(e.earliest, None);

    let triggered = record("2020-01-01", &[("T-1", Some("2025-03-01"))], false);
    assert_eq!(
        f.at(&triggered, &[], date("2026-02-28")).outcome,
        Outcome::NotEligible
    );
    assert_eq!(
        f.at(&triggered, &[], date("2026-03-01")).outcome,
        Outcome::Eligible
    );
}

#[test]
fn a_record_under_several_series_waits_for_the_last_of_them() {
    let f = Fixture::new();
    let r = record(
        "2024-01-17",
        &[("T-3", None), ("T-1", Some("2026-01-17"))],
        false,
    );
    assert_eq!(f.at(&r, &[], date("2027-01-17")).outcome, Outcome::Eligible);
    let r = record(
        "2024-01-17",
        &[("T-3", None), ("T-1", Some("2026-06-02"))],
        false,
    );
    let e = f.at(&r, &[], date("2027-01-17"));
    assert_eq!(e.outcome, Outcome::NotEligible);
    assert_eq!(e.earliest, Some(date("2027-06-02")));
}

#[test]
fn a_held_record_is_never_eligible_whatever_its_schedule_says() {
    let f = Fixture::new();
    let matter = Identifier::parse(MATTER).unwrap();
    let series: [&[(&str, Option<&str>)]; 3] = [
        &[("T-3", None)],
        &[("T-1", Some("2024-06-01"))],
        &[("T-3", None), ("T-1", Some("2024-06-01"))],
    ];
    for s in series {
        let applied = record("2024-01-17", s, true);
        let free = record("2024-01-17", s, false);
        for day in days("2024-01-17", "2031-12-31").step_by(7) {
            for (r, unapplied) in [(&applied, &[][..]), (&free, &[matter.clone()][..])] {
                let e = f.at(r, unapplied, day);
                assert_eq!(e.outcome, Outcome::NotEligible, "{s:?} as of {day}");
                assert!(
                    e.reasons.iter().any(|r| matches!(r, Reason::Held { .. })),
                    "{s:?} as of {day}: {:?}",
                    e.reasons
                );
            }
        }
        assert_eq!(
            f.at(&free, &[], date("2031-12-31")).outcome,
            Outcome::Eligible
        );
    }
}

#[test]
fn a_permanent_series_blocks_and_an_unknown_one_cannot_be_evaluated() {
    let f = Fixture::new();
    let far = date("2199-01-01");
    let permanent = record("2000-01-01", &[("T-3", None), ("P-1", None)], false);
    let e = f.at(&permanent, &[], far);
    assert_eq!(e.outcome, Outcome::NotEligible);
    assert!(e.reasons.contains(&Reason::Permanent(vec!["P-1".into()])));
    assert_eq!(e.earliest, None);

    let unknown = record("2000-01-01", &[("T-3", None), ("X-9", None)], false);
    let e = f.at(&unknown, &[], far);
    assert_eq!(e.outcome, Outcome::CannotEvaluate);
    assert!(e
        .reasons
        .contains(&Reason::UnknownSeries(vec!["X-9".into()])));

    let none = record("2000-01-01", &[], false);
    let e = f.at(&none, &[], far);
    assert_eq!(e.outcome, Outcome::NotEligible);
    assert_eq!(e.reasons, vec![Reason::NoSeries]);
}

struct Root {
    _dir: tempfile::TempDir,
    root: PathBuf,
    paths: Vec<PathBuf>,
    settings: Settings,
    schedule: Schedule,
    version: String,
}

const AS_OF: &str = "2026-10-01";

impl Root {
    fn new(seed: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("corpus");
        corpus::run(&corpus::Options {
            out: out.clone(),
            seed,
            count: 150,
            as_of: AS_OF.into(),
            mix: Vec::new(),
            unfinished_intent: false,
            nara: examples().join("schedule/grs-transmittal36.csv"),
            demo: None,
        })
        .unwrap();
        let root = out.join("root");
        let settings = Settings::load(root.join("settings.toml")).unwrap();
        let store = Store::open(root.join("schedule"));
        let version = store.current().unwrap().unwrap();
        let (schedule, _) = store.load(&version).unwrap();
        let mut paths = Vec::new();
        files(&out.join("shares"), &mut paths);
        paths.sort();
        Self {
            _dir: dir,
            root,
            paths,
            settings,
            schedule,
            version: version.as_str().to_owned(),
        }
    }

    fn context(&self) -> Context<'_> {
        Context {
            schedule: &self.schedule,
            schedule_version: &self.version,
            settings: &self.settings,
            as_of: date(AS_OF),
        }
    }

    fn plan(&self) -> Plan {
        let (mut plan, _) = Plan::make(
            &self.paths,
            self.context(),
            &no_holds,
            &Mounts::of(&self.settings),
            Identifier::parse("01927a55-2b1c-7e4d-9f6a-3c4d5e6f7a8b").unwrap(),
            instant(),
            "test",
        )
        .unwrap();
        assert!(plan.records.len() >= 5, "{} planned", plan.records.len());
        plan.approved_by = vec!["rm@example.com".into()];
        plan
    }

    fn register(&self) -> Register {
        Register::open(self.root.join("register"))
    }
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn instant() -> Instant {
    Instant {
        date: date(AS_OF),
        hour: 12,
        minute: 0,
        second: 0,
        nanosecond: 0,
    }
}

fn no_holds(_: &Record, _: &DocumentMut) -> Result<Vec<Identifier>, Error> {
    Ok(Vec::new())
}

struct Certified {
    manifest: Manifest,
    destroyed: Option<u64>,
    text: String,
}

fn certifier(into: &RefCell<Option<Certified>>) -> impl Fn(&Facts<'_>) -> (String, Vec<u8>) + '_ {
    move |facts: &Facts<'_>| {
        let text = certificate::text(facts);
        *into.borrow_mut() = Some(Certified {
            manifest: facts.manifest.clone(),
            destroyed: facts.disposition.records_destroyed,
            text: text.clone(),
        });
        ("certificate.txt".into(), text.into_bytes())
    }
}

fn run<'a>(
    r: &'a Root,
    plan: &'a Plan,
    matcher: &'a dyn fileroom::dispose::ScopeMatcher,
) -> Run<'a> {
    Run {
        root: &r.root,
        plan,
        context: r.context(),
        matcher,
        host: "host".into(),
        user: "user".into(),
        component: "test".into(),
        certificate: None,
        operator_verified: false,
    }
}

fn destroyed_ids(m: &Manifest) -> Vec<String> {
    m.rows
        .iter()
        .filter(|row| row.outcome == Some(Done::Destroyed))
        .map(|row| row.id.to_string())
        .collect()
}

#[test]
fn a_plan_nobody_approved_or_made_for_another_day_deletes_nothing() {
    let r = Root::new(7);
    let mut plan = r.plan();
    let before = r.register().last().unwrap();
    let check = |result: Result<_, Error>, plan: &Plan| {
        assert!(result.is_err());
        assert!(plan.records.iter().all(|p| p.path.exists()));
        assert_eq!(r.register().last().unwrap(), before);
    };

    let approved = std::mem::take(&mut plan.approved_by);
    check(
        dispose(&run(&r, &plan, &no_holds), &mut instant, &mut |_| {}),
        &plan,
    );
    plan.approved_by = approved;

    let mut other = run(&r, &plan, &no_holds);
    other.context.as_of = date("2026-10-02");
    check(dispose(&other, &mut instant, &mut |_| {}), &plan);
    let mut other = run(&r, &plan, &no_holds);
    other.context.schedule_version = "another";
    check(dispose(&other, &mut instant, &mut |_| {}), &plan);

    let mut settings = r.settings.clone();
    settings.operator_identity = Some(OperatorIdentity::Verified);
    let mut unverified = run(&r, &plan, &no_holds);
    unverified.context.settings = &settings;
    let result = dispose(&unverified, &mut instant, &mut |_| {});
    assert!(matches!(
        result,
        Err(Error::Refused(Refusal::OperatorIdentity))
    ));
    check(result, &plan);
}

#[test]
fn a_run_destroys_only_what_still_matches_its_plan_and_certifies_only_that() {
    let r = Root::new(7);
    let plan = r.plan();
    let n = plan.records.len();
    let planned: Vec<&Path> = plan.records.iter().map(|p| p.path.as_path()).collect();
    let stranger = r
        .paths
        .iter()
        .find(|p| !planned.contains(&p.as_path()) && p.extension().is_some_and(|e| e == "slpc"))
        .unwrap();
    let replaced = std::fs::read(stranger).unwrap();
    std::fs::write(planned[0], &replaced).unwrap();
    std::fs::remove_file(planned[1]).unwrap();
    let held_id = plan.records[2].id.clone();
    let source = std::fs::read(planned[3]).unwrap();
    let mut flyleaf = fileroom::slpc::Container::open(planned[3])
        .unwrap()
        .flyleaf_bytes()
        .to_vec();
    flyleaf.extend_from_slice(b"# edited after the plan\n");
    let mut edited = std::io::Cursor::new(Vec::new());
    fileroom::slpc::Repack::new(std::io::Cursor::new(&source))
        .flyleaf_bytes(&flyleaf)
        .write(&mut edited)
        .unwrap();
    let edited = edited.into_inner();
    std::fs::write(planned[3], &edited).unwrap();
    let matter = Identifier::parse(MATTER).unwrap();
    let late_hold = move |rec: &Record, _: &DocumentMut| {
        Ok(if rec.id == held_id {
            vec![matter.clone()]
        } else {
            Vec::new()
        })
    };

    let certified = RefCell::new(None);
    let render = certifier(&certified);
    let mut run = run(&r, &plan, &late_hold);
    run.certificate = Some(&render);
    let summary = dispose(&run, &mut instant, &mut |_| {}).unwrap();

    assert_eq!(summary.destroyed(), n - 4);
    assert_eq!(summary.skipped(), 4);
    assert_eq!(summary.failed(), 0);
    let reasons: Vec<Option<&str>> = summary.outcomes[..4]
        .iter()
        .map(|o| o.reason.as_deref())
        .collect();
    assert_eq!(reasons[0], Some("changed_since_plan"));
    assert_eq!(reasons[1], Some("changed_since_plan"));
    assert!(reasons[2].unwrap().starts_with("held:"), "{reasons:?}");
    assert_eq!(reasons[3], Some("changed_since_plan"));
    assert_eq!(std::fs::read(planned[3]).unwrap(), edited);
    assert_eq!(std::fs::read(planned[0]).unwrap(), replaced);
    assert!(planned[2].exists());
    assert!(planned[4..].iter().all(|p| !p.exists()));

    drop(run);
    drop(render);
    let c = certified.into_inner().unwrap();
    let expected: Vec<String> = plan.records[4..].iter().map(|p| p.id.to_string()).collect();
    assert_eq!(destroyed_ids(&c.manifest), expected);
    assert_eq!(c.destroyed, Some((n - 4) as u64));
    assert_eq!(c.manifest.rows.len(), n);
    assert!(c.text.contains(&format!("Records destroyed: {}", n - 4)));
    for (row, planned) in c.manifest.rows.iter().zip(&plan.records).take(4) {
        assert_eq!(row.outcome, Some(Done::Skipped), "{}", planned.id);
        assert!(c.text.contains(&format!("{}\t", planned.id)));
    }
    assert!(r.register().verify().unwrap().intact());
}

fn crash<F: FnOnce()>(f: F) {
    let quiet = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    std::panic::set_hook(quiet);
    assert!(result.is_err(), "the run was meant to be cut off");
}

fn recovery<'a>(
    r: &'a Root,
    sequence: u32,
    render: &'a fileroom::dispose::run::Renderer<'a>,
) -> Recovery<'a> {
    Recovery {
        root: &r.root,
        sequence,
        confirmed_by: Agent {
            email: "ops@example.com".into(),
            id: "ops".into(),
        },
        component: "test".into(),
        settings: &r.settings,
        certificate: Some(render),
        operator_verified: false,
    }
}

#[test]
fn a_run_cut_off_between_deleting_and_journaling_is_recovered_with_nothing_destroyed_twice() {
    let r = Root::new(7);
    let plan = r.plan();
    let n = plan.records.len();
    crash(|| {
        let _ = dispose(&run(&r, &plan, &no_holds), &mut instant, &mut |p| {
            if p.index == 2 {
                panic!("cut off after the second record");
            }
        });
    });
    let sequence = r.register().last().unwrap();
    assert!(!r.register().final_path(sequence).exists());
    assert!(plan.records[..2].iter().all(|p| !p.path.exists()));
    assert!(plan.records[2..].iter().all(|p| p.path.exists()));
    std::fs::remove_file(&plan.records[2].path).unwrap();

    let certified = RefCell::new(None);
    let render = certifier(&certified);
    let recovered = recover(&recovery(&r, sequence, &render), &mut instant).unwrap();
    assert_eq!(
        (recovered.journaled, recovered.unknown, recovered.present),
        (2, 1, n - 3)
    );
    let c = certified.take().unwrap();
    let outcomes: Vec<(Option<Done>, &str)> = c
        .manifest
        .rows
        .iter()
        .map(|row| (row.outcome, row.reason.as_str()))
        .collect();
    assert_eq!(
        &outcomes[..3],
        &[
            (Some(Done::Destroyed), ""),
            (Some(Done::Destroyed), ""),
            (Some(Done::Unknown), ""),
        ]
    );
    assert!(outcomes[3..]
        .iter()
        .all(|o| *o == (Some(Done::Skipped), "not_attempted")));
    assert_eq!(c.destroyed, Some(2));
    assert!(c.text.contains("finished by recovery"));
    assert!(plan.records[3..].iter().all(|p| p.path.exists()));

    let again = recover(&recovery(&r, sequence, &render), &mut instant);
    assert!(matches!(again, Err(Error::Refused(Refusal::AlreadyFinal(s))) if s == sequence));

    let mut rerun = run(&r, &plan, &no_holds);
    rerun.certificate = Some(&render);
    let summary = dispose(&rerun, &mut instant, &mut |_| {}).unwrap();
    assert_eq!(summary.destroyed(), n - 3);
    let second = certified.take().unwrap();
    let mut all = destroyed_ids(&c.manifest);
    all.extend(destroyed_ids(&second.manifest));
    let mut unique = all.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), all.len(), "a record destroyed twice");
    assert_eq!(all.len(), n - 1);
    assert!(plan.records.iter().all(|p| !p.path.exists()));
    assert!(r.register().verify().unwrap().intact());
}

#[test]
fn a_run_cut_off_before_its_first_deletion_is_recovered_with_everything_still_present() {
    let r = Root::new(7);
    let plan = r.plan();
    let n = plan.records.len();
    let dies = |_: &Record, _: &DocumentMut| -> Result<Vec<Identifier>, Error> {
        panic!("cut off before the first record")
    };
    crash(|| {
        let _ = dispose(&run(&r, &plan, &dies), &mut instant, &mut |_| {});
    });
    let sequence = r.register().last().unwrap();
    assert!(r.register().intent_path(sequence).exists());
    assert!(plan.records.iter().all(|p| p.path.exists()));

    let next = dispose(&run(&r, &plan, &no_holds), &mut instant, &mut |_| {});
    assert!(matches!(next, Err(Error::Refused(Refusal::Unfinished(_)))));
    assert!(plan.records.iter().all(|p| p.path.exists()));

    let certified = RefCell::new(None);
    let render = certifier(&certified);
    let recovered = recover(&recovery(&r, sequence, &render), &mut instant).unwrap();
    assert_eq!(
        (recovered.journaled, recovered.unknown, recovered.present),
        (0, 0, n)
    );
    let c = certified.take().unwrap();
    assert!(destroyed_ids(&c.manifest).is_empty());
    assert_eq!(c.destroyed, Some(0));
    assert!(plan.records.iter().all(|p| p.path.exists()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_plan_refuses_an_eligible_record_whose_name_is_not_utf8_and_names_it() {
    use std::os::unix::ffi::OsStrExt;

    let root = Root::new(11);
    let make = |paths: &[PathBuf]| {
        Plan::make(
            paths,
            root.context(),
            &no_holds,
            &Mounts::of(&root.settings),
            Identifier::parse("01927a55-2b1c-7e4d-9f6a-3c4d5e6f7a8b").unwrap(),
            instant(),
            "test",
        )
    };
    let (_, considered) = make(&root.paths).unwrap();
    let rename = |pick: bool| {
        let from = considered
            .iter()
            .find(|c| c.planned == pick && c.evaluation.is_some())
            .map(|c| c.path.clone())
            .unwrap();
        let mut name = b"bad\xff-".to_vec();
        name.extend_from_slice(from.file_name().unwrap().as_bytes());
        let to = from.with_file_name(std::ffi::OsStr::from_bytes(&name));
        std::fs::rename(&from, &to).unwrap();
        (from, to)
    };

    let (from, to) = rename(false);
    let paths: Vec<PathBuf> = root
        .paths
        .iter()
        .map(|p| if *p == from { to.clone() } else { p.clone() })
        .collect();
    make(&paths).expect("an ineligible record is left out whatever its name");

    let (from, to) = rename(true);
    let paths: Vec<PathBuf> = paths
        .iter()
        .map(|p| if *p == from { to.clone() } else { p.clone() })
        .collect();
    match make(&paths) {
        Err(Error::Refused(Refusal::PathNotUtf8(path))) => assert_eq!(path, to),
        other => panic!("{other:?}"),
    }
    let message = Error::Refused(Refusal::PathNotUtf8(to)).to_string();
    assert!(
        message.contains("bad") && message.contains("rename"),
        "{message}"
    );
}
