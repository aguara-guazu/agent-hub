use std::error::Error;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, INVALID_JOIN_MESSAGE, Identity,
    JoinCoordinator, JoinLeader, JoinPeer, JoinResult, MemberPort, MemberRecord, NetError,
    NetFuture, OutgoingJoin, identity, join_proof_v2,
};

mod support;

use support::signed_roster;

const CHANNEL: &str = "018f47f2-a600-7ba4-a43f-f4ac61844f4f";

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const NOW: i64 = 1_000_000;

struct Port {
    key: Secret,
    admitted: Mutex<usize>,
    completed: Mutex<usize>,
}

/// Set once the admitted hub is removed from the channel.
static REMOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl MemberPort for Port {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async { Ok(hub('a')?.public().id.clone()) })
    }

    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move {
            let removed = REMOVED.load(Ordering::Acquire) && hub_id == hub('b')?.public().id;
            Ok(channel_id == CHANNEL && !removed)
        })
    }

    fn member_channels(&self) -> NetFuture<'_, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn member<'a>(&'a self, _: &'a str, _: &'a str) -> NetFuture<'a, Option<MemberRecord>> {
        Box::pin(async { Ok(None) })
    }

    fn channel_creator<'a>(&'a self, _: &'a str) -> NetFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

impl AdmissionPort for Port {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async move {
            *self.admitted.lock().map_err(|_| lock_error())? += 1;
            if attempt.proof_valid(&self.key)? {
                Ok(Some(AdmissionGrant {
                    channel_id: CHANNEL.to_owned(),
                    key: self.key.clone(),
                    roster: signed_roster(&hub('a')?, CHANNEL, &attempt.peer, &attempt.leader)?,
                    project: (attempt.protocol == 2)
                        .then(|| object(vec![("status", text("none"))])),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn complete(&self, _accepted: hub_net::JoinAccepted) -> NetFuture<'_, ()> {
        Box::pin(async move {
            if self.key.expose().starts_with("ee") {
                return Err(NetError::new(409, "join_rejected", "no se pudo completar"));
            }
            *self.completed.lock().map_err(|_| lock_error())? += 1;
            Ok(())
        })
    }
}

fn lock_error() -> NetError {
    NetError::new(500, "test_lock", "lock poisoned")
}

fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

/// Hub `a` creates the channel and hub `b` joins it.
fn hub(id: char) -> Result<Identity, NetError> {
    let seed = if id == 'a' { "AQEB" } else { "AgIC" };
    identity(
        Some(Secret::new(seed.repeat(10) + "CQk")),
        format!("Hub {id}"),
    )
}

/// The connection as the joiner sees it, then as the creator does.
fn peers() -> Result<(JoinPeer, JoinPeer), NetError> {
    let creator = hub('a')?.public().clone();
    let joiner = hub('b')?.public().clone();
    Ok((
        JoinPeer {
            identity: creator.clone(),
            local_hub_id: joiner.id.clone(),
            local_noise: "1".repeat(64),
            remote_noise: "2".repeat(64),
        },
        JoinPeer {
            identity: joiner,
            local_hub_id: creator.id,
            local_noise: "2".repeat(64),
            remote_noise: "1".repeat(64),
        },
    ))
}

#[tokio::test]
async fn v2_join_completes_once_and_rejects_wrong_late_or_replayed_results() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("11".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let creator = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, creator_peer) = peers()?;
    let outgoing = OutgoingJoin::new(port.key.clone());
    let leader = JoinLeader {
        id: "leader".into(),
        label: "Líder".into(),
    };

    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        leader,
        "018f47f2-a661-7b7d-a847-327e7928e912",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        NOW,
    )?;
    let reply = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?;
    let gate = reply.gate.ok_or("an acceptance has no gate")?;
    assert!(gate().await?);
    REMOVED.store(true, Ordering::Release);
    assert!(!gate().await?);
    REMOVED.store(false, Ordering::Release);
    let response = reply.frame;
    let result = joiner
        .handle_result(&joiner_peer, &response, 1_024, NOW + 1)
        .await?;
    assert!(matches!(result, JoinResult::Accepted { legacy: false }));
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, 1);

    assert_eq!(
        joiner
            .handle_result(&joiner_peer, &response, 1_024, NOW + 2)
            .await?,
        JoinResult::Ignored
    );
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, 1);

    let second = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a662-7ba4-a43f-f4ac61844f4f",
        "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
        NOW,
    )?;
    let second_response = creator
        .handle_request(&creator_peer, &second, 4_096, NOW)
        .await?
        .frame;
    let wrong_peer = JoinPeer {
        identity: identity(Some(Secret::new("BAQE".repeat(10) + "CQk")), "Hub c")?
            .public()
            .clone(),
        ..joiner_peer.clone()
    };
    assert_eq!(
        joiner
            .handle_result(&wrong_peer, &second_response, 1_024, NOW + 1)
            .await?,
        JoinResult::Ignored
    );
    let mut forged = second_response.clone();
    if let JsValue::Object(entries) = &mut forged {
        for (key, value) in entries.iter_mut() {
            if key.to_utf8().as_deref() == Some("proof") {
                *value = text(&"0".repeat(64));
            }
        }
    }
    let mut unknown = second_response.clone();
    if let JsValue::Object(entries) = &mut unknown {
        entries.push(("extra".into(), JsValue::Null));
    }
    assert!(
        joiner
            .handle_result(&joiner_peer, &unknown, 1_024, NOW + 1)
            .await
            .is_err()
    );
    assert!(
        joiner
            .handle_result(&joiner_peer, &second_response, 60_000_000, NOW + 1)
            .await
            .is_err()
    );
    assert_eq!(
        joiner
            .handle_result(&joiner_peer, &forged, 1_024, NOW + 1)
            .await?,
        JoinResult::Ignored
    );

    let third = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a66b-7ba4-a43f-f4ac61844f4f",
        "JJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJJ",
        NOW,
    )?;
    let third_response = creator
        .handle_request(&creator_peer, &third, 4_096, NOW)
        .await?
        .frame;
    assert_eq!(
        joiner
            .handle_result(&joiner_peer, &third_response, 1_024, NOW + 20_001)
            .await?,
        JoinResult::Accepted { legacy: false }
    );

    let fourth = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a66c-7ba4-a43f-f4ac61844f4f",
        "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK",
        NOW,
    )?;
    let fourth_response = creator
        .handle_request(&creator_peer, &fourth, 4_096, NOW)
        .await?
        .frame;
    assert!(
        joiner
            .drop_unanswered(NOW + 20_001)?
            .contains(&joiner_peer.identity.id)
    );
    assert_eq!(
        joiner
            .handle_result(&joiner_peer, &fourth_response, 1_024, NOW + 20_001)
            .await?,
        JoinResult::Ignored
    );
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, 2);
    Ok(())
}

#[tokio::test]
async fn false_and_cross_channel_proofs_return_only_generic_refusal() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("22".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let creator = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, creator_peer) = peers()?;
    let wrong = Secret::new("33".repeat(32));
    let outgoing = OutgoingJoin::new(wrong);
    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a663-7ba4-a43f-f4ac61844f4f",
        "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC",
        NOW,
    )?;
    let response = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?
        .frame;
    let repeated = creator
        .handle_request(&creator_peer, &request, 4_096, NOW + 1)
        .await?
        .frame;
    assert_eq!(repeated, response);
    assert_eq!(*port.admitted.lock().map_err(|_| lock_error())?, 4);
    assert_eq!(response.get("ok"), Some(&JsValue::Bool(false)));
    assert!(INVALID_JOIN_MESSAGE.contains("Código inválido o revocado"));
    assert!(response.get("roster").is_none());
    assert!(response.get("project").is_none());
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, 0);
    Ok(())
}

#[tokio::test]
async fn two_authenticated_v2_refusals_enable_v1_fallback() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("44".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let creator = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, creator_peer) = peers()?;
    let outgoing = OutgoingJoin::new(port.key.clone());
    for (index, request) in [
        "018f47f2-a664-7ba4-a43f-f4ac61844f4f",
        "018f47f2-a665-7ba4-a43f-f4ac61844f4f",
    ]
    .into_iter()
    .enumerate()
    {
        joiner.begin(
            &outgoing,
            &joiner_peer,
            JoinLeader {
                id: "leader".into(),
                label: "Líder".into(),
            },
            request,
            if index == 0 {
                "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD"
            } else {
                "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE"
            },
            NOW,
        )?;
        let refusal = object(vec![
            ("type", text("ih_join_result")),
            ("request", text(request)),
            ("ok", JsValue::Bool(false)),
        ]);
        let result = joiner
            .handle_result(&joiner_peer, &refusal, 128, NOW + 1)
            .await?;
        assert_eq!(
            result,
            JoinResult::Refused {
                ask_again: true,
                retry_legacy: index == 1
            }
        );
    }

    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a666-7ba4-a43f-f4ac61844f4f",
        "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
        NOW,
    )?;
    let response = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?
        .frame;
    assert!(response.get("version").is_none());
    let result = joiner
        .handle_result(&joiner_peer, &response, 1_024, NOW + 1)
        .await?;
    assert_eq!(result, JoinResult::Accepted { legacy: true });

    let second = Arc::new(Port {
        key: Secret::new("55".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    for (port, request) in [
        (&second, "018f47f2-a668-7ba4-a43f-f4ac61844f4f"),
        (&port, "018f47f2-a669-7ba4-a43f-f4ac61844f4f"),
    ] {
        let creator = JoinCoordinator::new(Arc::clone(port));
        let request = joiner.begin(
            &OutgoingJoin::new(port.key.clone()),
            &joiner_peer,
            JoinLeader {
                id: "leader".into(),
                label: "Líder".into(),
            },
            request,
            "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH",
            NOW,
        )?;
        let response = creator
            .handle_request(&creator_peer, &request, 4_096, NOW)
            .await?
            .frame;
        assert_eq!(response.get("version"), Some(&JsValue::Number(2.0)));
    }

    let abandoned = OutgoingJoin::new(port.key.clone());
    let request = joiner.begin(
        &abandoned,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a66a-7ba4-a43f-f4ac61844f4f",
        "IIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIII",
        NOW,
    )?;
    let response = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?
        .frame;
    drop(abandoned);
    let completed = *port.completed.lock().map_err(|_| lock_error())?;
    assert_eq!(
        joiner
            .handle_result(&joiner_peer, &response, 1_024, NOW + 1)
            .await?,
        JoinResult::Ignored
    );
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, completed);
    Ok(())
}

#[tokio::test]
async fn a_leader_label_with_a_lone_surrogate_is_admitted_unchanged() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("66".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let creator = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, creator_peer) = peers()?;
    let outgoing = OutgoingJoin::new(port.key.clone());
    let label = hub_js::JsString::from_units(vec![u16::from(b'L'), 0xd800]);
    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: label.clone(),
        },
        "018f47f2-a667-7ba4-a43f-f4ac61844f4f",
        "GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGG",
        NOW,
    )?;
    let sent = request
        .get("leader")
        .and_then(|leader| leader.get("label"))
        .and_then(JsValue::as_str_units);
    assert_eq!(sent, Some(&label));
    let response = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?
        .frame;
    assert_eq!(response.get("ok"), Some(&JsValue::Bool(true)));
    Ok(())
}

#[tokio::test]
async fn a_join_this_hub_cannot_complete_ends_with_the_port_error() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("ee".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let creator = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, creator_peer) = peers()?;
    let outgoing = OutgoingJoin::new(port.key.clone());
    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        "018f47f2-a66c-7ba4-a43f-f4ac61844f4f",
        "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK",
        NOW,
    )?;
    let response = creator
        .handle_request(&creator_peer, &request, 4_096, NOW)
        .await?
        .frame;
    let result = joiner
        .handle_result(&joiner_peer, &response, 1_024, NOW + 1)
        .await?;
    assert!(matches!(result, JoinResult::Failed(error) if error.code == "join_rejected"));
    Ok(())
}

/// An acceptance in version 2 with a good proof for `request`, carrying `roster`.
fn accepted(
    key: &Secret,
    request: &JsValue,
    joiner_peer: &JoinPeer,
    roster: JsValue,
) -> Result<JsValue, NetError> {
    let field = |name: &str| {
        request
            .get(name)
            .and_then(JsValue::as_str_units)
            .and_then(|value| value.to_utf8())
            .ok_or_else(lock_error)
    };
    let transcript = hub_net::JoinTranscript {
        request: field("request")?,
        nonce: field("nonce")?,
        joiner: joiner_peer.local_hub_id.clone(),
        creator: joiner_peer.identity.id.clone(),
        joiner_noise: joiner_peer.local_noise.clone(),
        creator_noise: joiner_peer.remote_noise.clone(),
    };
    let project = object(vec![("status", text("none"))]);
    let proof = join_proof_v2(key, "accept2", &transcript, Some(&roster), Some(&project))?;
    Ok(object(vec![
        ("type", text("ih_join_result")),
        ("request", text(&field("request")?)),
        ("version", JsValue::Number(2.0)),
        ("ok", JsValue::Bool(true)),
        ("proof", text(&proof)),
        ("roster", roster),
        ("project", project),
    ]))
}

#[tokio::test]
async fn a_roster_that_is_not_the_creators_never_reaches_the_port() -> TestResult {
    let port = Arc::new(Port {
        key: Secret::new("77".repeat(32)),
        admitted: Mutex::new(0),
        completed: Mutex::new(0),
    });
    let joiner = JoinCoordinator::new(Arc::clone(&port));
    let (joiner_peer, _) = peers()?;
    let outgoing = OutgoingJoin::new(port.key.clone());
    let member = hub('b')?.public().clone();
    let leader = JoinLeader {
        id: "leader".into(),
        label: "Líder".into(),
    };
    let stranger = identity(Some(Secret::new("AwMD".repeat(10) + "CQk")), "Another hub")?;
    let good = signed_roster(&hub('a')?, CHANNEL, &member, &leader)?;
    let JsValue::Object(mut renamed) = good.clone() else {
        return Err("the roster is not an object".into());
    };
    for (key, value) in &mut renamed {
        if key.to_utf8().as_deref() == Some("issued_at") {
            *value = text("1970-01-01T00:00:01.000Z");
        }
    }
    let refused = [
        signed_roster(&stranger, CHANNEL, &member, &leader)?,
        signed_roster(&hub('a')?, CHANNEL, stranger.public(), &leader)?,
        JsValue::Object(renamed),
    ];
    for (index, roster) in refused.into_iter().enumerate() {
        let request = joiner.begin(
            &outgoing,
            &joiner_peer,
            leader.clone(),
            &format!("018f47f2-a67{index}-7ba4-a43f-f4ac61844f4f"),
            "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK",
            NOW,
        )?;
        let answer = accepted(&port.key, &request, &joiner_peer, roster)?;
        let result = joiner
            .handle_result(&joiner_peer, &answer, 4_096, NOW + 1)
            .await?;
        let JoinResult::Failed(error) = result else {
            return Err("the roster was accepted".into());
        };
        assert_eq!(error.status, 403);
    }
    let shapeless = object(vec![("version", JsValue::Number(1.0))]);
    let request = joiner.begin(
        &outgoing,
        &joiner_peer,
        leader,
        "018f47f2-a679-7ba4-a43f-f4ac61844f4f",
        "KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK",
        NOW,
    )?;
    let answer = accepted(&port.key, &request, &joiner_peer, shapeless)?;
    assert!(
        joiner
            .handle_result(&joiner_peer, &answer, 4_096, NOW + 1)
            .await
            .is_err()
    );
    assert_eq!(*port.completed.lock().map_err(|_| lock_error())?, 0);
    Ok(())
}
