//! Drive: team and personal file storage — folders, versions, check-out, sharing with people and
//! roles, team folders, expiring public links, trash, quotas, search and storage reports.
//!
//! * Access control (`acl`): a caller's level on an item comes from their own space, their
//!   team-folder memberships and unexpired shares (to them or a role they hold) on the item or any
//!   folder above it. Folders, files, versions, shares, links, comments and activity are readable
//!   through the generic records API by Drive administrators only; everyone else reaches Drive
//!   through actions on their own Drive Space (generic API and MCP) and the Site endpoints, which
//!   check every item with `tree::open`. Nothing a person may not see is ever listed, counted,
//!   named in a breadcrumb or served.
//! * Content (`files`): bytes are stored through the kernel's file store, attached to their Drive
//!   file (so the platform's own file endpoints apply Drive File's access rules); every version is
//!   its own stored object; types come from the bytes.
//! * Sharing and public links (`sharing`), the data layer (`tree`), operations (`ops`), HTTP
//!   (`site`), reports (`reports`) and upkeep (`upkeep`). See `packages/drive/README.md`.

mod acl;
mod archive;
mod collab;
mod content;
mod custody;
mod dav;
mod derive;
mod docs;
mod files;
mod hooks;
mod images;
mod keys;
mod leaver;
mod office;
mod ops;
mod reports;
mod sharing;
mod site;
mod templates;
mod tree;
mod upkeep;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{HookRegistry, Kernel, Result};
use std::sync::Arc;

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// The manifest of Drive's add-on Browser editors (`addons/editors/app.yaml`): no code, only the
/// editors it contributes to `drive.editor`. It ships with Drive.
pub const EDITORS_MANIFEST: &str = include_str!("../addons/editors/app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

/// Registers this app's document hooks (and web endpoints). Call it inside the platform's registration of the app,
/// `hooks.app("drive", …)`: Drive takes its own vault handle there (its keys, `keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    keys::remember(hooks.vault());
    hooks.register("DriveSpace", Arc::new(hooks::SpaceHook));
    hooks.register("DriveRetention", Arc::new(custody::RetentionHook));
    hooks.register("DriveDerivativeRequest", Arc::new(derive::request::RequestHook));
    hooks.register("DriveImagePreset", Arc::new(derive::images::PresetHook));
    // What Drive makes of files: the job that makes it, and the confined helper its parsers run in.
    hooks.add_job_handler(Arc::new(derive::DeriveJob));
    hooks.add_helper("drive.parse", derive::helper);
    for entity in ["DriveFolder", "DriveFile", "DriveFileVersion", "DriveShare", "DriveLink", "DriveActivity", "DriveComment", "DriveStar", "DriveTemplate"] {
        hooks.register(entity, Arc::new(hooks::Guard));
    }
    hooks.add_site("drive", Arc::new(site::DriveSite));
    hooks.add_event_sink(Arc::new(leaver::Departures));
    hooks.add_doc_host(docs::PACKAGE, Arc::new(docs::LiveDocs));
}

/// This app's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::DriveReports)]
}

/// Periodic upkeep: every minute, on one replica at a time (advisory lock); must be idempotent and cheap.
/// Deletes for good what stayed in the trash too long and removes expired shares.
pub async fn maintenance(k: &Kernel, tenant: uuid::Uuid) -> Result<()> {
    upkeep::run(k, tenant).await
}

/// Now, as stored in datetime fields.
pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The instant a calendar day starts in time zone `tz` (UTC for unknown zones). When a daylight
/// saving change skips midnight, the day starts at its first local time.
pub(crate) fn day_start(tz: &str, date: NaiveDate) -> DateTime<Utc> {
    let midnight = date.and_time(NaiveTime::MIN);
    let Ok(zone) = tz.parse::<chrono_tz::Tz>() else { return midnight.and_utc() };
    for minutes in (0..=180).step_by(15) {
        if let Some(t) = zone.from_local_datetime(&(midnight + Duration::minutes(minutes))).earliest() {
            return t.with_timezone(&Utc);
        }
    }
    midnight.and_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_load_with_the_platform() {
        let mut all = ferrum_domain::packages().expect("platform packages");
        all.extend(packages().expect("drive packages"));
        let catalog = ferrum_meta::Catalog::from_packages(all).expect("catalog");
        assert!(catalog.package("drive").is_some());
        assert!(MANIFEST.contains("packages: [drive]"));
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        let routes: Vec<String> = m.routes().into_iter().map(|(r, _)| r).collect();
        assert_eq!(routes, ["drive", "sheets", "slides", "pdf"]);
        assert_eq!(m.public_paths(), ["drive/s"]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("drive", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
        ferrum_apps::AppManifest::parse(EDITORS_MANIFEST).expect("the add-on's app.yaml");
    }

    /// Drive's operator settings are declared under the names the platform's registry moves to it (`app: drive` in its
    /// `settings.yaml`), and its readers take what the server resolved (the table's value with nothing in the
    /// environment), at each use, so that a change is seen without a restart.
    #[test]
    fn its_settings_are_declared_and_read_from_what_the_server_resolved() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        let declared: Vec<(&str, &str, &str)> = m.operator_settings.iter().map(|s| (s.key.as_str(), s.env.as_str(), s.applies.as_str())).collect();
        assert_eq!(
            declared,
            [
                ("office_url", "FERRUM_OFFICE_URL", "live"),
                ("office_wopi_url", "FERRUM_OFFICE_WOPI_URL", "live"),
                ("office_ips", "FERRUM_OFFICE_IPS", "live"),
                ("editors_url", "FERRUM_EDITORS_URL", "live"),
                ("max_file_mb", "FERRUM_DRIVE_MAX_FILE_MB", "live"),
                ("max_zip_mb", "FERRUM_DRIVE_MAX_ZIP_MB", "live"),
                ("ffmpeg", "FERRUM_DRIVE_FFMPEG", "live"),
                ("ocr_url", "FERRUM_DRIVE_OCR_URL", "live"),
            ]
        );
        let vars = [
            "FERRUM_OFFICE_URL",
            "FERRUM_OFFICE_WOPI_URL",
            "FERRUM_OFFICE_IPS",
            "FERRUM_EDITORS_URL",
            "FERRUM_DRIVE_MAX_FILE_MB",
            "FERRUM_DRIVE_MAX_ZIP_MB",
            "FERRUM_DRIVE_FFMPEG",
            "FERRUM_DRIVE_OCR_URL",
        ];
        assert!(vars.iter().all(|v| std::env::var(v).is_err()), "nothing in the environment");
        let resolve = |pairs: &[(&str, &str)]| {
            ferrum_kernel::env::set(vars.iter().map(|v| (v.to_string(), pairs.iter().find(|(n, _)| n == v).map(|(_, x)| x.to_string()))).collect())
        };
        resolve(&[]);
        assert!(derive::media::ffmpeg().is_none(), "no ffmpeg unless the operator names one");
        assert_eq!(office::available(), serde_json::json!({"online": false, "browser": false}), "not set up: nothing offered");
        assert_eq!((site::max_file_bytes(), archive::max_bytes()), (32 << 20, 128 << 20), "the app's own defaults");
        resolve(&[
            ("FERRUM_OFFICE_URL", "http://office:9980/"),
            ("FERRUM_OFFICE_WOPI_URL", "http://ferrum:5150"),
            ("FERRUM_EDITORS_URL", "https://editors.example.com"),
            ("FERRUM_DRIVE_MAX_FILE_MB", "64"),
            ("FERRUM_DRIVE_MAX_ZIP_MB", "256"),
        ]);
        assert_eq!(office::available(), serde_json::json!({"online": true, "browser": true}), "the stored addresses reach Drive");
        assert_eq!((site::max_file_bytes(), archive::max_bytes()), (64 << 20, 256 << 20), "the stored limits reach Drive");
        // A live change (another snapshot swapped in) is seen at the next use, without a restart.
        resolve(&[("FERRUM_DRIVE_FFMPEG", "/usr/bin/ffmpeg")]);
        assert_eq!(derive::media::ffmpeg(), Some(std::path::PathBuf::from("/usr/bin/ffmpeg")));
        resolve(&[("FERRUM_DRIVE_MAX_FILE_MB", "8")]);
        assert_eq!((site::max_file_bytes(), office::available()["online"].clone()), (8 << 20, serde_json::json!(false)));
    }

    #[test]
    fn days_start_at_local_midnight_across_daylight_saving() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        // New York leaves daylight saving on 2026-11-01: that day lasts 25 hours.
        assert_eq!(day_start("America/New_York", d("2026-11-01")), utc("2026-11-01T04:00:00Z"));
        assert_eq!(day_start("America/New_York", d("2026-11-02")), utc("2026-11-02T05:00:00Z"));
        // ... and enters it on 2026-03-08: 23 hours.
        assert_eq!(day_start("America/New_York", d("2026-03-08")), utc("2026-03-08T05:00:00Z"));
        assert_eq!(day_start("America/New_York", d("2026-03-09")), utc("2026-03-09T04:00:00Z"));
        assert_eq!(day_start("Asia/Kolkata", d("2026-06-01")), utc("2026-05-31T18:30:00Z"));
        assert_eq!(day_start("Not/AZone", d("2026-06-01")), utc("2026-06-01T00:00:00Z"));
        // Havana skipped midnight (00:00 → 01:00) on 2026-03-08: the day starts at 01:00 local.
        assert_eq!(day_start("America/Havana", d("2026-03-08")), utc("2026-03-08T05:00:00Z"));
    }
}
