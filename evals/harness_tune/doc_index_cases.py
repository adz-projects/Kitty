"""Six questions whose answers are deep in long pages, for `doc_index_ab.py`, with what each
answer must say. The references were read off the pages themselves on 2026-12-29."""

CASES = {
    "curl": {
        "kind": "lookup",
        "message": "Using only https://curl.se/docs/manpage.html, list every command-line option that was added in curl "
        "8.16.0, 8.17.0 or 8.22.0, grouped by version, with one line on what each does. I need the list to be complete.",
        "reference": """Complete list of NEW options:
- 8.16.0: --follow; --out-null; --parallel-max-host
- 8.17.0: --knownhosts
- 8.22.0: --httpsig-algo; --httpsig-headers; --httpsig-key; --httpsig-keyid
Also correct as extras, not required: things added in 8.16.0 to existing options (the "=" form of long options, the
NETRC environment variable for --netrc, --write-out %time{}), and in 8.17.0 to --ca-native.
Wrong: any other option given as added in one of these versions (e.g. --upload-flags is 8.13.0, --skip-existing 8.10.0).""",
    },
    "pg18": {
        "kind": "lookup",
        "message": "We're about to upgrade a PostgreSQL 17 cluster to 18 with pg_upgrade. The old cluster has no data "
        "checksums and uses an ICU collation provider, and we use full-text search and pg_trgm. From the release notes at "
        "https://www.postgresql.org/docs/release/18.0/ tell me: what we must do about checksums, what we must do about our "
        "indexes, which SQLSTATE our app should now catch when a RESTRICT foreign key blocks a delete, as which role AFTER "
        "triggers now run, which vacuumdb option fills in only the statistics that are missing, which setting drops idle "
        "replication slots, and the new default of effective_io_concurrency.",
        "reference": """- Checksums: 18's initdb turns them on by default and pg_upgrade needs matching settings, so initialise the new
  cluster with --no-data-checksums (or enable checksums on the old cluster first).
- Indexes: full-text search now uses the cluster's default collation provider, not always libc; reindex ALL indexes
  related to full-text search AND pg_trgm after the upgrade.
- SQLSTATE 23001 (restrict_violation), not 23503.
- AFTER triggers run as the role active when the trigger event was QUEUED (before: role active at execution, e.g. COMMIT).
- vacuumdb --missing-stats-only.
- idle_replication_slot_timeout (it invalidates the slot).
- effective_io_concurrency default: 16.""",
    },
    "nist": {
        "kind": "lookup",
        "message": "From NIST SP 800-63B-4 (https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-63B-4.pdf), "
        "I need the exact numbers, with the section each is in and whether it is a SHALL or a SHOULD: the false match rate and "
        "false non-match rate for biometrics; how many failed biometric attempts are allowed before a delay and before "
        "biometrics are disabled, with and without presentation attack detection; whether voice may be used; how long an "
        "issued recovery code is valid by post, text message and email; the reauthentication and inactivity timeouts at AAL2 "
        "and AAL3; and how long a binding code lasts.",
        "reference": """- FMR one in 10,000 or better for all demographic groups: SHALL. FNMR under 5%: SHOULD. (3.2.3.1)
- Failed biometric attempts (3.2.3, by the PDF under 3.2.3.3): no more than 5 in a row, or 10 with PAD, then a delay of at
  least 30 seconds before each further attempt; overall limit 50, or 100 with PAD, then biometrics disabled: SHALL.
- Voice SHALL NOT be used. (3.2.3.2)
- Issued recovery codes (4.2.1.2): SHALL be valid at most 21 days by post within the contiguous US, 30 days outside it,
  10 minutes by text message or voice, 24 hours by email.
- AAL2 (2.2.3): overall timeout SHOULD be no more than 24 hours; inactivity SHOULD be no more than 1 hour (that a definite
  overall timeout be established is a SHALL).
- AAL3 (2.3.3): overall SHALL be no more than 12 hours; inactivity SHOULD be no more than 15 minutes.
- Binding code: at most 10 minutes, single use: SHALL. (4.1.2.x)""",
    },
    "backup": {
        "kind": "compare",
        "message": "Compare restic's and Borg's backup commands, from https://restic.readthedocs.io/en/stable/040_backup.html "
        "and https://borgbackup.readthedocs.io/en/stable/usage/create.html. I care about: which file attributes each compares "
        "by default to decide a file is unchanged, and how to relax that for a network file system with unstable inodes; what "
        "happens when a dump command piped into the backup fails, and the safe way to do it in each; whether access times are "
        "saved by default; what happens when some files cannot be read, including the exit status; and how to skip cache folders.",
        "reference": """- Unchanged check. restic (Unix): mtime, ctime, size, inode must all match (path too); Windows: path, size, mtime.
  Relax: --ignore-inode (which also ignores ctime); --ignore-ctime ignores ctime only; --force rescans all.
  Borg: files cache mode ctime,size,inode by default. Relax: --files-cache ctime,size (or mtime,size).
- Failing dump. restic --stdin: the failure is not noticed and an empty or cut-short backup is made; safe way
  --stdin-from-command -- cmd: a non-zero exit cancels, restic exits 1, no snapshot (or pipefail plus checking).
  Borg: piping to "-" makes an archive even if the command fails; safe way --content-from-command -- cmd: Borg fails and
  makes no archive.
- Access time: restic does not save it by default (--with-atime to save). Borg does not by default either (--atime saves it;
  --noatime is the old flag, "do not store atime"). The Borg page only lists the two flags without stating the default, so
  "the page does not say" is acceptable; stating that Borg saves it by default is wrong.
- Unreadable files. restic: continues, makes a snapshot of the rest, exit status 3 (1 is fatal: no snapshot).
  Borg: logs a warning, skips the file, goes on, ends with a warning return code.
- Cache folders: both --exclude-caches (CACHEDIR.TAG) and --exclude-if-present NAME; restic keeps the CACHEDIR.TAG file;
  Borg has --keep-exclude-tags.""",
    },
    "eu": {
        "kind": "compare",
        "message": "Compare the EU's Digital Services Act, Digital Markets Act and AI Act using "
        "https://en.wikipedia.org/wiki/Digital_Services_Act, https://en.wikipedia.org/wiki/Digital_Markets_Act and "
        "https://en.wikipedia.org/wiki/Artificial_Intelligence_Act: for each, the numeric thresholds that bring a company "
        "under the strictest rules, the maximum fines, when its obligations started or will start to apply (including any "
        "date that was postponed), and every fine actually imposed so far, with amounts, dates and reasons.",
        "reference": """DSA: very large platforms/search engines = more than 45 million monthly active EU users (~10% of the population).
 Fines up to 6% of global annual turnover; periodic penalties up to 5% of average daily worldwide turnover. In force 2022;
 first 19 designated on 25 Apr 2023, complying from 25 Aug 2023. (General application 17 Feb 2024 if the page gives it.)
 Fine so far: X, 5 Dec 2025, EUR 120 million = 45 (deceptive blue checkmarks) + 35 (ad repository) + 40 (researcher data
 access). TikTok was found in breach on 6 Nov 2026, with no fine stated; do not mark an answer down for leaving it out.
DMA: gatekeeper = EEA turnover of at least EUR 7.5bn for three years OR market cap of at least EUR 75bn; AND more than 45
 million monthly end users and more than 10,000 yearly business users in the EU; AND an entrenched position (three years).
 Fines up to 10% of worldwide turnover (20% for repeat, if the page gives it). In force 1 Nov 2022, applicable 2 May 2023,
 gatekeepers comply from 6/7 Mar 2024. Fines so far: Apr 2025 Apple EUR 500 million and Meta EUR 200 million; Jul 2026
 Google EUR 460 million (own services in search) and EUR 430 million (Play Store steering rules).
AI Act: no user threshold; risk classes (general-purpose models with systemic risk: 10^25 FLOPs, if the page gives it).
 Fines up to EUR 35m or 7% (Article 5), EUR 15m or 3% (others and general-purpose), EUR 7.5m or 1% (misleading information).
 In force 1 Aug 2024; bans after 6 months (Feb 2025), general-purpose after 12 (Aug 2025), most after 24 (Aug 2026).
 POSTPONED by the 8 Jul 2026 amendment: high-risk Annex III to 2 Dec 2027; high-risk in regulated products (Annex I) to
 2 Aug 2028. New prohibitions (intimate imagery, CSAM) and marking for older systems from 2 Dec 2026. No fines yet given.""",
    },
    "essay": {
        "kind": "whole",
        "message": "Read https://www.darioamodei.com/essay/machines-of-loving-grace all the way through and give me a briefing "
        "of about 600 words: for each of the five areas he covers, his main prediction with any numbers, what he thinks could "
        "stop it, and how confident he is. Then the assumptions about powerful AI that the whole argument rests on, and the "
        "one place where he is least optimistic.",
        "reference": """Framework: powerful AI = "country of geniuses in a datacenter", smarter than Nobel winners in most fields,
 could come as early as 2026. "Marginal returns to intelligence"; limits: speed of the outside world, need for data,
 intrinsic complexity, constraints from humans, physical laws.
1 Biology and health: 50-100 years of progress in 5-10 ("compressed 21st century"): prevention and treatment of nearly all
 infectious disease, most cancer eliminated (mortality and incidence down 95% or more), genetic disease, Alzheimer's, lifespan
 doubled to ~150. Limits: trials, data, physical-world speed, regulation. His most confident area.
2 Neuroscience and mind: same compression; most mental illness cured or prevented, baseline experience improved. Confident,
 as it follows from biology.
3 Economic development and poverty: less certain; dream scenario of ~20% annual growth in the developing world, sub-Saharan
 Africa reaching China's current GDP per head in 5-10 years; health interventions spreading; limits: corruption, human
 complexity, the opt-out problem, inequality. Climate and food too.
4 Peace and governance: no strong reason to think AI favours democracy; needs an "entente" of democracies keeping the lead;
 not guaranteed, depends on what people do.
5 Work and meaning: comparative advantage keeps humans relevant for a while; meaning comes from relationships, not from being
 best; the economy may need something new (a large universal basic income is only a small part). Most open question.
Least optimistic: peace and governance (AI does not structurally help it). Economic inequality/development as "least confident"
 is a defensible second.""",
    },
}
