//! Colmenis addition: linked channels on the relay (linked channels ADR
//! D130-D136; COL-517, COL-523).
//!
//! A linked channel is an ordinary channel of its host community that
//! carries a mark only BuilderLab sets (`POST /operator/channels/linked`).
//! Partner people take part as community guests granted that one channel,
//! through the same operator roster writes BuilderLab uses for any guest.
//! These tests pin what clients and guests cannot do around it; the rest of
//! the guest rules are pinned in `community_guest_postgres_tests` and
//! `colmenis_db::community_roster` (`a_community_guest_cannot_admit_agents_through_owner_delegation`).

use std::sync::Arc;

use colmenis_core::channel::MemberRole;
use colmenis_core::TenantContext;
use colmenis_db::channel::LinkedMark;
use colmenis_db::community_roster::OperatorRosterRole;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, state,
};
use crate::api::relay_members::{check_relay_membership, MembershipDecision};
use crate::handlers::ingest::{ingest_event, IngestError, IngestResult};
use crate::state::AppState;

/// Store `mark` on `channel` as the operator route does, and republish its
/// group-state events.
async fn mark(state: &Arc<AppState>, tenant: &TenantContext, channel: Uuid, mark: LinkedMark) {
    state
        .db
        .set_channel_linked(
            tenant.community(),
            channel,
            &state.relay_keypair.public_key().to_bytes(),
            mark,
        )
        .await
        .expect("store the mark");
    crate::handlers::side_effects::emit_group_discovery_events(tenant, state, channel)
        .await
        .expect("republish kind:39000");
}

/// The `linked` tags of the channel's live kind:39000.
async fn linked_tags(state: &AppState, tenant: &TenantContext, channel: Uuid) -> Vec<Vec<String>> {
    group_state_tags(state, tenant, channel, 39000)
        .await
        .into_iter()
        .filter(|tag| tag[0] == "linked")
        .collect()
}

/// COL-523 (b): a client kind:9002 edit neither sets, changes nor clears the
/// mark. A `linked` tag alone is not a metadata edit and is refused; next to
/// a real change it is ignored, and the republished kind:39000 keeps the
/// stored mark. Mutation: read the mark from the edit's tags, or drop it
/// from the snapshot that a client edit republishes → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_client_edit_neither_sets_nor_clears_the_linked_mark() {
    let state = state().await;
    let tenant = community(&state, "linked-edit").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;

    // Unmarked: the owner cannot mark it.
    assert!(
        edit_channel(&state, &tenant, &owner, channel, &[&["linked"]])
            .await
            .is_err(),
        "a lone linked tag is not a metadata edit"
    );
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel,
        &[
            &["about", "set by a client"],
            &["linked", "community_knowledge"],
        ],
    )
    .await
    .expect("edit about");
    assert!(linked_tags(&state, &tenant, channel).await.is_empty());
    assert_eq!(
        state
            .db
            .channel_linked_mark(tenant.community(), channel)
            .await
            .expect("mark"),
        LinkedMark::default()
    );

    // Marked by the operator: a client edit keeps it, with or without tags
    // that try to change it.
    mark(&state, &tenant, channel, LinkedMark::new(true, false)).await;
    assert_eq!(
        linked_tags(&state, &tenant, channel).await,
        vec![vec!["linked".to_owned()]]
    );
    for tags in [
        vec![&["about", "renamed by a client"][..]],
        vec![
            &["topic", "partners"][..],
            &["linked", "community_knowledge"][..],
        ],
        vec![&["purpose", "shared work"][..], &["linked", "false"][..]],
    ] {
        edit_channel(&state, &tenant, &owner, channel, &tags)
            .await
            .unwrap_or_else(|error| panic!("edit {tags:?}: {error}"));
        assert_eq!(
            linked_tags(&state, &tenant, channel).await,
            vec![vec!["linked".to_owned()]],
            "after {tags:?}"
        );
    }
    let tags = group_state_tags(&state, &tenant, channel, 39000).await;
    assert!(
        tags.contains(&vec!["purpose".to_owned(), "shared work".to_owned()]),
        "the edit itself was published: {tags:?}"
    );

    // With community knowledge, and back off: only the operator changes it.
    mark(&state, &tenant, channel, LinkedMark::new(true, true)).await;
    edit_channel(&state, &tenant, &owner, channel, &[&["about", "again"]])
        .await
        .expect("edit about");
    assert_eq!(
        linked_tags(&state, &tenant, channel).await,
        vec![vec!["linked".to_owned(), "community_knowledge".to_owned()]]
    );
    mark(&state, &tenant, channel, LinkedMark::default()).await;
    assert!(linked_tags(&state, &tenant, channel).await.is_empty());
}

fn accepted(result: Result<IngestResult, IngestError>, what: &str) {
    match result {
        Ok(result) if result.accepted => {}
        Ok(result) => panic!("{what}: not accepted: {:?}", result.message),
        Err(error) => panic!("{what}: {error:?}"),
    }
}

fn refused(result: Result<IngestResult, IngestError>, what: &str) {
    assert!(
        !result.is_ok_and(|result| result.accepted),
        "{what} must be refused"
    );
}

async fn post(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel: Uuid,
) -> Result<IngestResult, IngestError> {
    let event = EventBuilder::new(Kind::Custom(9), "hello")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h tag"),
            Tag::parse(["client", &Uuid::new_v4().to_string()]).expect("client tag"),
        ])
        .sign_with_keys(keys)
        .expect("sign");
    ingest_event(state, tenant, event, http_auth(keys)).await
}

/// COL-523 (c): a partner person granted one linked channel the way
/// BuilderLab grants link guests (`/operator/members/upsert` with `guest`,
/// then `/operator/channel-members/upsert`) reads and posts only there, sees
/// nothing of the host's other channels or of members it shares no channel
/// with, and cannot admit an agent through owner delegation (an agent
/// assertion's `nostr_owner_pubkey` or NIP-OA), while a member of the host
/// can. Mutation: let guests delegate, or give a guest open channels → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_link_guest_sees_only_its_linked_channel_and_admits_no_agent() {
    let state = crate::state::tests::test_state_configured(|config| {
        config.community_guests = true;
    })
    .await;
    let tenant = community(&state, "linked-guest").await;
    let community_id = tenant.community();
    let (owner, member, guest) = (Keys::generate(), Keys::generate(), Keys::generate());
    for (keys, role) in [
        (&owner, OperatorRosterRole::Admin),
        (&member, OperatorRosterRole::Member),
        (&guest, OperatorRosterRole::Guest),
    ] {
        let _ = state
            .db
            .upsert_relay_member_as_operator(
                community_id,
                &keys.public_key().to_hex(),
                role,
                Uuid::new_v4(),
                &state.relay_keypair,
            )
            .await
            .expect("roster upsert");
    }
    let linked = create_channel(&state, &tenant, &owner, &[]).await;
    let open = create_channel(&state, &tenant, &owner, &[]).await;
    let private = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    mark(&state, &tenant, linked, LinkedMark::new(true, false)).await;
    let relay_key = state.relay_keypair.public_key().to_bytes();
    state
        .db
        .put_channel_member_as_operator(
            community_id,
            linked,
            &guest.public_key().to_bytes(),
            MemberRole::Member,
            &relay_key,
        )
        .await
        .expect("grant the linked channel");
    state.invalidate_membership(&tenant, linked, &guest.public_key().to_bytes());

    // Reads: only the linked channel.
    let access = state
        .get_channel_access_cached(community_id, &guest.public_key().to_bytes())
        .await
        .expect("guest access");
    assert_eq!(access.implicit, vec![linked]);
    let member_access = state
        .get_channel_access_cached(community_id, &member.public_key().to_bytes())
        .await
        .expect("member access");
    assert!(member_access.implicit.contains(&open));
    assert!(!member_access.implicit.contains(&private));

    // Writes: only the linked channel.
    accepted(
        post(&state, &tenant, &guest, linked).await,
        "the guest posts in the linked channel",
    );
    refused(
        post(&state, &tenant, &guest, open).await,
        "a guest post in an open channel of the host",
    );
    refused(
        post(&state, &tenant, &guest, private).await,
        "a guest post in a private channel of the host",
    );

    // Global events: its channel peers only, not the rest of the host.
    let scope = crate::community_guest::guest_global_scope(
        &state,
        community_id,
        &guest.public_key().to_bytes(),
    )
    .await
    .expect("a guest has a scope");
    let profile = |keys: &Keys| {
        EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(keys)
            .expect("sign")
    };
    assert!(scope.allows(&profile(&owner), None), "the channel's owner");
    assert!(!scope.allows(&profile(&member), None), "a host member");

    // Agents: a guest's agent is not admitted, a member's is.
    let admission = crate::state::tests::test_state_configured(|config| {
        config.community_guests = true;
        config.require_relay_membership = true;
        config.allow_nip_oa_auth = true;
    })
    .await;
    let agent = Keys::generate();
    let agent_key = agent.public_key().to_bytes();
    let now = nostr::Timestamp::now().as_secs();
    for (delegator, admitted) in [(&guest, false), (&member, true)] {
        let via_token = check_relay_membership(
            &admission,
            community_id,
            &agent_key,
            None,
            None,
            Some(delegator.public_key()),
        )
        .await
        .expect("agent assertion admission");
        let tag = colmenis_sdk::nip_oa::compute_auth_tag(delegator, &agent.public_key(), "")
            .expect("NIP-OA tag");
        let via_nip_oa = check_relay_membership(
            &admission,
            community_id,
            &agent_key,
            Some(tag.as_str()),
            Some(now),
            None,
        )
        .await
        .expect("NIP-OA admission");
        let expected = if admitted {
            MembershipDecision::ViaOwner(delegator.public_key())
        } else {
            MembershipDecision::Denied
        };
        assert_eq!(via_token, expected, "agent assertion");
        assert_eq!(via_nip_oa, expected, "NIP-OA");
    }
}
