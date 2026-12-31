//! Channel files through the production entry points.

use super::*;
use colmenis_core::channel::{ChannelType, ChannelVisibility};
use sqlx::PgPool;

const MIB: i64 = 1024 * 1024;
const LIMITS: FileLimits = FileLimits {
    max_file_bytes: 50 * MIB,
    max_channel_bytes: 2 * 1024 * MIB,
};

struct Fixture {
    db: Db,
    community: CommunityId,
    channel: Uuid,
    owner: Vec<u8>,
}

fn key(seed: u8) -> Vec<u8> {
    vec![seed; 32]
}

fn hash(seed: char) -> String {
    seed.to_string().repeat(64)
}

fn person(pubkey: &[u8]) -> FileActor<'_> {
    FileActor {
        pubkey,
        agent: false,
    }
}

fn file<'a>(path: &'a str, sha256: &'a str, size: i64) -> NewFile<'a> {
    NewFile {
        path,
        name: channel_file::file_name(path),
        sha256,
        size,
        mime: "application/pdf",
    }
}

async fn fixture() -> Fixture {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("test database");
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("files-{}.example", community.simple()))
        .execute(&pool)
        .await
        .expect("community");
    let db = Db::from_pool(pool);
    let community = CommunityId::from_uuid(community);
    let owner = key(1);
    let channel = db
        .create_channel(
            community,
            &format!("files-{}", Uuid::new_v4().simple()),
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("channel")
        .id;
    Fixture {
        db,
        community,
        channel,
        owner,
    }
}

impl Fixture {
    async fn join(&self, pubkey: &[u8], role: &str) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(self.community.as_uuid())
        .bind(self.channel)
        .bind(pubkey)
        .bind(role)
        .execute(&self.db.pool)
        .await
        .expect("join channel");
    }

    async fn uploaded(&self, actor: &[u8], sha: char) {
        sqlx::query(
            "INSERT INTO media_uploaders (community_id, sha256, pubkey) VALUES ($1, $2, $3) \
             ON CONFLICT DO NOTHING",
        )
        .bind(self.community.as_uuid())
        .bind(hash(sha))
        .bind(actor)
        .execute(&self.db.pool)
        .await
        .expect("record uploader");
    }

    async fn put(&self, actor: &[u8], path: &str, sha: char, size: i64) -> FileOutcome<FileWrite> {
        self.uploaded(actor, sha).await;
        self.db
            .put_channel_file(
                self.community,
                self.channel,
                person(actor),
                file(path, &hash(sha), size),
                LIMITS,
            )
            .await
            .expect("put file")
    }

    async fn folder(&self, actor: &[u8], path: &str) -> FileOutcome<FileEntry> {
        self.db
            .create_channel_folder(self.community, self.channel, person(actor), path)
            .await
            .expect("create folder")
    }

    async fn paths(&self, actor: &[u8], prefix: &str) -> FileOutcome<Vec<String>> {
        Ok(self
            .db
            .list_channel_files(
                self.community,
                self.channel,
                person(actor),
                prefix,
                None,
                500,
            )
            .await
            .expect("list")?
            .files
            .into_iter()
            .map(|entry| entry.path)
            .collect())
    }

    async fn move_to(&self, actor: &[u8], from: &str, to: &str) -> FileOutcome<FileWrite> {
        self.db
            .move_channel_files(self.community, self.channel, person(actor), from, to)
            .await
            .expect("move")
    }

    async fn delete(&self, actor: &[u8], path: &str) -> FileOutcome<FileWrite> {
        self.db
            .delete_channel_files(self.community, self.channel, person(actor), path)
            .await
            .expect("delete")
    }

    async fn settings(
        &self,
        actor: &[u8],
        files_write: Option<FilesWrite>,
        knowledge: Option<bool>,
    ) -> FileOutcome<SettingsWrite> {
        self.db
            .update_channel_file_settings(
                self.community,
                self.channel,
                person(actor),
                files_write,
                knowledge,
            )
            .await
            .expect("settings")
    }

    /// This community's feed rows as `(op, path, from)`.
    async fn feed(&self) -> Vec<(String, Option<String>, Option<String>)> {
        let mut seen = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .db
                .channel_file_changes(after, MAX_CHANGES_PAGE)
                .await
                .expect("changes");
            let Some(last) = page.last() else {
                break;
            };
            after = last.seq;
            seen.extend(
                page.into_iter()
                    .filter(|change| change.community_id == *self.community.as_uuid())
                    .map(|change| (change.op, change.path, change.from)),
            );
        }
        seen
    }

    async fn rows(&self, path: &str) -> (i64, i64) {
        sqlx::query_as(
            "SELECT count(*) FILTER (WHERE deleted_at IS NULL), \
                    count(*) FILTER (WHERE deleted_at IS NOT NULL) \
             FROM channel_files WHERE community_id = $1 AND channel_id = $2 AND path = $3",
        )
        .bind(self.community.as_uuid())
        .bind(self.channel)
        .bind(path)
        .fetch_one(&self.db.pool)
        .await
        .expect("count rows")
    }
}

fn op(
    op: &str,
    path: Option<&str>,
    from: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    (
        op.to_owned(),
        path.map(str::to_owned),
        from.map(str::to_owned),
    )
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_tree_is_written_listed_moved_and_deleted() {
    let f = fixture().await;
    let member = key(2);
    f.join(&member, "member").await;

    let folder = f.folder(&f.owner, "/contratos").await.expect("folder");
    assert!(folder.folder && folder.sha256.is_none());
    assert_eq!(folder.index_state, "off");
    let written = f
        .put(&member, "/contratos/2026/acme.pdf", 'a', 10)
        .await
        .expect("upload");
    let entry = written.live().next().expect("new entry");
    assert_eq!(entry.name, "acme.pdf");
    assert_eq!(entry.uploaded_by, member);
    assert_eq!(entry.index_state, "off");
    f.put(&member, "/notas.txt", 'b', 5).await.expect("upload");

    // One live entry per path; a new version tombstones the old one.
    let version = f
        .put(&f.owner, "/notas.txt", 'c', 6)
        .await
        .expect("new version");
    assert_eq!(
        version.entries.len(),
        1,
        "a version announces its path once"
    );
    assert_eq!(f.rows("/notas.txt").await, (1, 1));
    let current = version.live().next().expect("current version");
    assert_eq!(current.sha256.as_deref(), Some(hash('c').as_str()));
    assert_eq!(
        current.uploaded_by, f.owner,
        "a version records its uploader"
    );

    // A folder, a file below a file, or a file over a folder collide.
    for refused in [
        f.folder(&f.owner, "/contratos").await.map(drop),
        f.put(&f.owner, "/contratos", 'd', 1).await.map(drop),
        f.put(&f.owner, "/notas.txt/x", 'd', 1).await.map(drop),
        f.folder(&f.owner, "/notas.txt/y").await.map(drop),
    ] {
        assert_eq!(refused, Err(FileRefusal::PathExists));
    }

    assert_eq!(
        f.paths(&member, "/").await,
        Ok(vec![
            "/contratos".to_owned(),
            "/contratos/2026/acme.pdf".to_owned(),
            "/notas.txt".to_owned(),
        ])
    );
    assert_eq!(
        f.paths(&member, "/contratos").await,
        Ok(vec![
            "/contratos".to_owned(),
            "/contratos/2026/acme.pdf".to_owned()
        ])
    );
    assert_eq!(f.paths(&member, "/contrat").await, Ok(Vec::new()));

    // Pages follow byte order and resume after the cursor.
    let page =
        f.db.list_channel_files(f.community, f.channel, person(&member), "/", None, 2)
            .await
            .expect("page")
            .expect("allowed");
    assert_eq!(page.files.len(), 2);
    let cursor = page.next_cursor.expect("more");
    let rest =
        f.db.list_channel_files(
            f.community,
            f.channel,
            person(&member),
            "/",
            Some(&cursor),
            2,
        )
        .await
        .expect("page")
        .expect("allowed");
    assert_eq!(rest.files.len(), 1);
    assert_eq!(rest.files[0].path, "/notas.txt");
    assert_eq!(rest.next_cursor, None);

    let download =
        f.db.channel_file(f.community, f.channel, person(&member), "/notas.txt")
            .await
            .expect("download")
            .expect("allowed");
    assert_eq!(download.sha256.as_deref(), Some(hash('c').as_str()));
    assert_eq!(
        f.db.channel_file(f.community, f.channel, person(&member), "/contratos")
            .await
            .expect("download"),
        Err(FileRefusal::NotFound),
        "a folder has no blob"
    );

    // Moving a folder moves its children and leaves tombstones.
    assert_eq!(
        f.move_to(&member, "/contratos", "/contratos/viejos").await,
        Err(FileRefusal::InvalidPath)
    );
    assert_eq!(
        f.move_to(&member, "/contratos", "/notas.txt").await,
        Err(FileRefusal::PathExists)
    );
    assert_eq!(
        f.move_to(&member, "/nada", "/otra").await,
        Err(FileRefusal::NotFound)
    );
    let moved = f
        .move_to(&member, "/contratos", "/legal")
        .await
        .expect("move");
    assert_eq!(moved.live().count(), 2);
    assert_eq!(moved.tombstones().count(), 2);
    let names: Vec<_> = moved
        .live()
        .map(|e| (e.path.as_str(), e.name.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![("/legal", "legal"), ("/legal/2026/acme.pdf", "acme.pdf")]
    );
    let acme = moved
        .live()
        .find(|e| e.path == "/legal/2026/acme.pdf")
        .expect("moved file");
    assert_eq!(acme.uploaded_by, member, "a move keeps the uploader");
    assert_eq!(f.rows("/contratos/2026/acme.pdf").await, (0, 1));

    // Deleting a folder deletes its children.
    let deleted = f.delete(&f.owner, "/legal").await.expect("delete");
    assert_eq!(deleted.entries.len(), 2);
    assert!(deleted.entries.iter().all(|e| e.deleted));
    assert_eq!(
        f.paths(&member, "/").await,
        Ok(vec!["/notas.txt".to_owned()])
    );
    assert_eq!(
        f.delete(&f.owner, "/legal").await,
        Err(FileRefusal::NotFound)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn permissions_follow_the_channel_role() {
    let f = fixture().await;
    let (member, other, guest, bot, agent, outsider) =
        (key(2), key(3), key(4), key(5), key(6), key(7));
    f.join(&member, "member").await;
    f.join(&other, "member").await;
    f.join(&guest, "guest").await;
    f.join(&bot, "bot").await;
    f.join(&agent, "member").await;
    sqlx::query("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)")
        .bind(f.community.as_uuid())
        .bind(&agent)
        .bind(&member)
        .execute(&f.db.pool)
        .await
        .expect("agent profile");

    f.put(&member, "/mine.txt", 'a', 1)
        .await
        .expect("member uploads");
    f.put(&other, "/theirs.txt", 'b', 1)
        .await
        .expect("member uploads");

    // Only the blob's uploader may name it.
    assert_eq!(
        f.db.put_channel_file(
            f.community,
            f.channel,
            person(&member),
            file("/borrowed.txt", &hash('b'), 1),
            LIMITS,
        )
        .await
        .expect("put"),
        Err(FileRefusal::UnknownBlob)
    );
    // A non-member learns nothing.
    assert_eq!(f.paths(&outsider, "/").await, Err(FileRefusal::NotFound));
    assert_eq!(
        f.put(&outsider, "/x", 'c', 1).await,
        Err(FileRefusal::NotFound)
    );
    // A guest reads only.
    assert!(f.paths(&guest, "/").await.is_ok());
    assert_eq!(
        f.put(&guest, "/x", 'c', 1).await,
        Err(FileRefusal::Forbidden)
    );
    assert_eq!(f.folder(&guest, "/x").await, Err(FileRefusal::Forbidden));
    // Agents use search only, by channel role or by owner link.
    for agent in [&bot, &agent] {
        assert_eq!(f.paths(agent, "/").await, Err(FileRefusal::Forbidden));
        assert_eq!(
            f.put(agent, "/x", 'c', 1).await,
            Err(FileRefusal::Forbidden)
        );
    }
    assert_eq!(
        f.db.list_channel_files(
            f.community,
            f.channel,
            FileActor {
                pubkey: &member,
                agent: true,
            },
            "/",
            None,
            10,
        )
        .await
        .expect("list"),
        Err(FileRefusal::Forbidden)
    );
    // A member deletes only its own files.
    assert_eq!(
        f.delete(&member, "/theirs.txt").await,
        Err(FileRefusal::Forbidden)
    );
    f.delete(&member, "/mine.txt").await.expect("own file");
    // Only owners and admins change settings.
    assert_eq!(
        f.settings(&member, Some(FilesWrite::Admins), None).await,
        Err(FileRefusal::Forbidden)
    );
    let changed = f
        .settings(&f.owner, Some(FilesWrite::Admins), None)
        .await
        .expect("owner changes settings");
    assert_eq!(changed.settings.files_write, FilesWrite::Admins);
    assert!(!changed.settings.knowledge);
    assert_eq!(
        f.db.channel_file_settings(f.community, f.channel, person(&guest))
            .await
            .expect("settings"),
        Ok(changed.settings)
    );
    // With files_write = admins, a member only reads.
    assert_eq!(
        f.put(&member, "/y", 'c', 1).await,
        Err(FileRefusal::Forbidden)
    );
    assert_eq!(
        f.move_to(&other, "/theirs.txt", "/z").await,
        Err(FileRefusal::Forbidden)
    );
    assert_eq!(
        f.delete(&other, "/theirs.txt").await,
        Err(FileRefusal::Forbidden)
    );
    f.put(&f.owner, "/y", 'c', 1).await.expect("owner uploads");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn size_limits_are_enforced() {
    let f = fixture().await;
    let limits = FileLimits {
        max_file_bytes: 10,
        max_channel_bytes: 25,
    };
    for sha in ['a', 'b', 'c', 'd'] {
        f.uploaded(&f.owner, sha).await;
    }
    let put = |path: &'static str, sha: char, size: i64| {
        let db = f.db.clone();
        let (community, channel, owner) = (f.community, f.channel, f.owner.clone());
        async move {
            db.put_channel_file(
                community,
                channel,
                person(&owner),
                file(path, &hash(sha), size),
                limits,
            )
            .await
            .expect("put")
        }
    };
    assert_eq!(put("/big", 'a', 11).await, Err(FileRefusal::TooLarge));
    put("/a", 'a', 10).await.expect("at the file limit");
    put("/b", 'b', 10).await.expect("within the channel limit");
    assert_eq!(put("/c", 'c', 6).await, Err(FileRefusal::QuotaExceeded));
    // A new version replaces the old size; a deleted file frees its bytes.
    put("/b", 'd', 10)
        .await
        .expect("a version is not counted twice");
    f.delete(&f.owner, "/a").await.expect("delete");
    put("/c", 'c', 6).await.expect("freed bytes");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn knowledge_feeds_changes_and_index_states() {
    let f = fixture().await;
    f.put(&f.owner, "/before.pdf", 'a', 1)
        .await
        .expect("upload");
    assert!(f.feed().await.is_empty(), "no feed while knowledge is off");

    let on = f.settings(&f.owner, None, Some(true)).await.expect("on");
    assert!(on.settings.knowledge);
    assert_eq!(on.entries.len(), 1);
    assert_eq!(on.entries[0].index_state, "pending");
    let uploaded = f
        .put(&f.owner, "/docs/new.pdf", 'b', 1)
        .await
        .expect("upload");
    assert_eq!(
        uploaded.live().next().expect("entry").index_state,
        "pending"
    );
    f.folder(&f.owner, "/empty").await.expect("folder");
    f.move_to(&f.owner, "/docs", "/papers").await.expect("move");
    f.delete(&f.owner, "/before.pdf").await.expect("delete");

    // The knowledge service reports states; a stale blob is ignored.
    let set = |path: &'static str, sha: char, state: IndexState| {
        let db = f.db.clone();
        let (community, channel) = (f.community, f.channel);
        async move {
            db.set_channel_file_index_state(
                community,
                channel,
                path,
                &hash(sha),
                state,
                Some("reason"),
            )
            .await
            .expect("set state")
        }
    };
    let indexed = set("/papers/new.pdf", 'b', IndexState::Failed)
        .await
        .expect("current blob");
    assert_eq!(indexed.index_state, "failed");
    assert_eq!(indexed.index_reason.as_deref(), Some("reason"));
    assert_eq!(set("/papers/new.pdf", 'z', IndexState::Indexed).await, None);
    assert_eq!(set("/gone.pdf", 'b', IndexState::Indexed).await, None);

    let off = f.settings(&f.owner, None, Some(false)).await.expect("off");
    assert_eq!(off.entries.len(), 1);
    assert_eq!(off.entries[0].index_state, "off");
    assert_eq!(off.entries[0].index_reason, None);
    assert_eq!(
        set("/papers/new.pdf", 'b', IndexState::Indexed).await,
        None,
        "states are ignored while knowledge is off"
    );
    f.put(&f.owner, "/after.pdf", 'c', 1).await.expect("upload");

    assert_eq!(
        f.feed().await,
        vec![
            op("knowledge_on", None, None),
            op("upsert", Some("/before.pdf"), None),
            op("upsert", Some("/docs/new.pdf"), None),
            op("move", Some("/papers/new.pdf"), Some("/docs/new.pdf")),
            op("delete", Some("/before.pdf"), None),
            op("knowledge_off", None, None),
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn files_follow_the_channel_lifecycle() {
    let f = fixture().await;
    f.put(&f.owner, "/a.pdf", 'a', 1).await.expect("upload");
    f.settings(&f.owner, None, Some(true)).await.expect("on");

    f.db.archive_channel(f.community, f.channel)
        .await
        .expect("archive");
    assert_eq!(f.paths(&f.owner, "/").await, Ok(vec!["/a.pdf".to_owned()]));
    assert_eq!(
        f.put(&f.owner, "/b.pdf", 'b', 1).await,
        Err(FileRefusal::Forbidden),
        "an archived channel's files are read-only"
    );
    assert_eq!(
        f.delete(&f.owner, "/a.pdf").await,
        Err(FileRefusal::Forbidden)
    );
    assert_eq!(
        f.settings(&f.owner, None, Some(false)).await,
        Err(FileRefusal::Forbidden)
    );
    f.db.unarchive_channel(f.community, f.channel)
        .await
        .expect("unarchive");
    f.put(&f.owner, "/b.pdf", 'b', 1)
        .await
        .expect("writable again");

    assert!(f
        .db
        .soft_delete_channel(f.community, f.channel)
        .await
        .expect("delete channel"));
    assert_eq!(f.paths(&f.owner, "/").await, Err(FileRefusal::NotFound));
    assert_eq!(f.rows("/a.pdf").await, (0, 1), "entries are tombstoned");
    assert_eq!(f.rows("/b.pdf").await, (0, 1));
    assert!(f
        .db
        .channel_file_members(f.community, f.channel)
        .await
        .expect("members")
        .is_none());

    assert_eq!(
        f.feed().await,
        vec![
            op("knowledge_on", None, None),
            op("upsert", Some("/a.pdf"), None),
            op("channel_archived", None, None),
            op("knowledge_on", None, None),
            op("upsert", Some("/a.pdf"), None),
            op("upsert", Some("/b.pdf"), None),
            op("channel_deleted", None, None),
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn members_are_listed_with_roles_and_settings() {
    let f = fixture().await;
    let (member, removed) = (key(2), key(3));
    f.join(&member, "member").await;
    f.join(&removed, "member").await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(removed)
    .execute(&f.db.pool)
    .await
    .expect("remove member");
    f.settings(&f.owner, None, Some(true)).await.expect("on");

    let listed =
        f.db.channel_file_members(f.community, f.channel)
            .await
            .expect("members")
            .expect("channel");
    assert!(listed.settings.knowledge);
    assert!(!listed.archived);
    let mut members = listed.members;
    members.sort();
    assert_eq!(
        members,
        vec![
            (f.owner.clone(), "owner".to_owned()),
            (member, "member".to_owned()),
        ]
    );
    let (community, host) =
        f.db.channel_file_community(f.channel)
            .await
            .expect("community")
            .expect("live channel");
    assert_eq!(community, f.community);
    assert!(host.ends_with(".example"));
    assert!(f
        .db
        .channel_file_community(Uuid::new_v4())
        .await
        .expect("community")
        .is_none());
    assert!(f
        .db
        .channel_file_members(f.community, Uuid::new_v4())
        .await
        .expect("members")
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fenced_community_refuses_file_writes() {
    let f = fixture().await;
    f.put(&f.owner, "/a.pdf", 'a', 1).await.expect("upload");
    crate::test_support::set_deletion_state(&f.db.pool, *f.community.as_uuid(), "fenced").await;
    let refused =
        f.db.put_channel_file(
            f.community,
            f.channel,
            person(&f.owner),
            file("/b.pdf", &hash('a'), 1),
            LIMITS,
        )
        .await;
    assert!(
        matches!(refused, Err(DbError::AccessDenied(_))),
        "a fenced community admits no file write: {refused:?}"
    );
    let refused = f
        .db
        .update_channel_file_settings(f.community, f.channel, person(&f.owner), None, Some(true))
        .await;
    assert!(
        matches!(refused, Err(DbError::AccessDenied(_))),
        "{refused:?}"
    );
    crate::test_support::set_deletion_state(&f.db.pool, *f.community.as_uuid(), "active").await;
}

/// Colmenis addition (COL-517): the linked-channel mark is stored
/// idempotently next to the file settings, which keep it and which it keeps,
/// is read by the kind:39000 snapshot and the member listing, and is refused
/// for DMs and for archived channels being marked. Mutation: let the file
/// settings upsert reset the mark, or skip the DM or archive check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_linked_mark_is_stored_idempotently_and_refused_for_dms_and_archived_channels() {
    let f = fixture().await;
    let operator = key(9);
    let set = |mark: LinkedMark| {
        let db = f.db.clone();
        let (community, channel, operator) = (f.community, f.channel, operator.clone());
        async move {
            db.set_channel_linked(community, channel, &operator, mark)
                .await
                .expect("set mark")
        }
    };
    let stored = || async {
        f.db.channel_linked_mark(f.community, f.channel)
            .await
            .expect("read mark")
    };
    assert_eq!(stored().await, LinkedMark::default());

    let linked = LinkedMark::new(true, false);
    assert_eq!(
        set(linked).await,
        LinkedWrite::Updated {
            previous: LinkedMark::default()
        }
    );
    assert_eq!(set(linked).await, LinkedWrite::Unchanged);
    assert_eq!(stored().await, linked);

    // File settings and the mark share the row without overwriting each other.
    f.settings(&f.owner, None, Some(true))
        .await
        .expect("knowledge on");
    assert_eq!(stored().await, linked);
    let with_knowledge = LinkedMark::new(true, true);
    assert_eq!(
        set(with_knowledge).await,
        LinkedWrite::Updated { previous: linked }
    );
    let listed =
        f.db.channel_file_members(f.community, f.channel)
            .await
            .expect("members")
            .expect("channel");
    assert!(
        listed.settings.knowledge,
        "the mark keeps the file settings"
    );
    assert_eq!(listed.linked, with_knowledge);
    assert_eq!(listed.channel_type, "stream");
    assert!(listed.name.starts_with("files-"), "{}", listed.name);

    let snapshot =
        f.db.lock_group_state_snapshot(f.community, f.channel, 39000, &key(8))
            .await
            .expect("snapshot");
    assert_eq!(snapshot.linked, with_knowledge);
    drop(snapshot);

    // community_knowledge means nothing without linked.
    assert_eq!(
        set(LinkedMark {
            linked: false,
            community_knowledge: true,
        })
        .await,
        LinkedWrite::Updated {
            previous: with_knowledge
        }
    );
    assert_eq!(stored().await, LinkedMark::default());

    // Archived: not marked, but unmarked.
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel)
        .execute(&f.db.pool)
        .await
        .expect("archive");
    assert!(matches!(set(linked).await, LinkedWrite::Refused(_)));
    assert_eq!(set(LinkedMark::default()).await, LinkedWrite::Unchanged);
    assert_eq!(stored().await, LinkedMark::default());

    // DMs, whatever the request.
    sqlx::query(
        "UPDATE channels SET channel_type = 'dm', archived_at = NULL \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.db.pool)
    .await
    .expect("make a DM");
    for mark in [linked, LinkedMark::default()] {
        assert!(
            matches!(set(mark).await, LinkedWrite::Refused(_)),
            "{mark:?}"
        );
    }
    let listed =
        f.db.channel_file_members(f.community, f.channel)
            .await
            .expect("members")
            .expect("a DM is listed");
    assert_eq!(listed.channel_type, "dm");

    // Unknown channels, and fenced communities.
    assert_eq!(
        f.db.set_channel_linked(f.community, Uuid::new_v4(), &operator, linked)
            .await
            .expect("unknown channel"),
        LinkedWrite::NotFound
    );
    crate::test_support::set_deletion_state(&f.db.pool, *f.community.as_uuid(), "fenced").await;
    let refused =
        f.db.set_channel_linked(f.community, f.channel, &operator, linked)
            .await;
    assert!(
        matches!(refused, Err(DbError::AccessDenied(_))),
        "{refused:?}"
    );
    crate::test_support::set_deletion_state(&f.db.pool, *f.community.as_uuid(), "active").await;
}
