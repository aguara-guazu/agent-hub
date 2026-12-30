//! `SharedProjects` of `sharing/projects.ts`: the identity of this hub, the policies of each shared
//! project, its invitations and its recovery.

use std::path::Path;

use hub_contracts::error::{check, parse};
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::{ContractError, Secret};
use hub_js::{JsValue, iso_string};
use hub_net::{
    Envelope, Identity, NetError, decode_invitation, digest, identity, random_key, recovery, seal,
    sign, unseal, validate_invitation, verify,
};
use hub_store::vault::Vault;
use hub_store::{Param, Transaction};
use serde_json::{Value, json};

use crate::data::{Data, head, js, new_id, object, to_text, truthy};
use crate::error::{Error, Result};
use crate::presence::{normalize_path, same_path};
use crate::projects::entities::{self, FOLDER};
use crate::sharing::policy::{
    LEASE_MS, active, field, identity_of, identity_value, items, member, member_id, role, text_of,
    time, unsigned, validate,
};
use crate::sql::{exists, flag, one, text, texts};

const IDENTITY_KEY: &str = "sharing-identity";
const DIVERGED: &str = "Dos administradores publicaron políticas incompatibles. Conservá ambas copias y elegí una \
     rama con la recuperación.";

/// A row of `shared_projects` with its current policy.
#[derive(Clone, Debug)]
pub struct Project {
    pub id: String,
    pub genesis: JsValue,
    pub policy: JsValue,
    pub policy_hash: String,
    pub enabled: bool,
    pub conflict: Option<String>,
}

#[derive(Debug)]
pub struct Membership {
    pub project: Project,
    pub who: Identity,
    pub member: JsValue,
}

/// What an imported invitation did.
#[derive(Clone, Debug, PartialEq)]
pub enum Imported {
    Applied {
        project: String,
        role: JsValue,
    },
    Unchanged {
        project: String,
    },
    /// Both branches were kept and the project marked in conflict. The transaction is to be
    /// committed before [`Imported::answer`] reports it.
    Diverged,
}

impl Imported {
    pub fn project(&self) -> Option<&str> {
        match self {
            Self::Applied { project, .. } | Self::Unchanged { project } => Some(project),
            Self::Diverged => None,
        }
    }

    /// The result as the reference returns it, or the failure of a diverged chain.
    pub fn answer(self) -> Result<JsValue> {
        Ok(match self {
            Self::Applied { project, role } => {
                object([("project_id", js(project)), ("role", role)])
            }
            Self::Unchanged { project } => object([
                ("project_id", js(project)),
                ("unchanged", JsValue::Bool(true)),
            ]),
            Self::Diverged => {
                let message = "Conflicto de administración; no se reemplazaron permisos existentes";
                return Err(Error::Store(hub_store::Error::rejected(message)));
            }
        })
    }
}

/// The error of `hub-net` with the status and text of 1.0.x: a phrase outside the word list is not
/// a domain refusal there, and the altered identity is capitalised.
pub(crate) fn net(error: NetError) -> Error {
    match error.message.as_str() {
        "Frase de recuperación inválida" => {
            Error::Store(hub_store::Error::rejected(error.message))
        }
        "identidad alterada" => Error::Refused(ContractError::new(422, "Identidad alterada")),
        _ => Error::Refused(ContractError::new(error.status, error.message)),
    }
}

/// The shared projects within one transaction. The first use of the identity creates it, so that
/// transaction is to be a write one.
pub struct Book<'a, 't> {
    pub sql: &'a Transaction<'t>,
    pub vault: &'a Vault,
    pub now_ms: i64,
}

impl Book<'_, '_> {
    fn now(&self) -> String {
        iso_string(self.now_ms).unwrap_or_default()
    }

    pub fn identity(&self) -> Result<Identity> {
        let stored = match self.vault.read(IDENTITY_KEY)? {
            Some(stored) => stored.expose().clone(),
            None => {
                let seed = random_key().map_err(net)?;
                let created = object([("seed", js(seed.expose())), ("name", js("Mi Hub"))]);
                self.save_identity(&created)?;
                created
            }
        };
        let seed = Secret::new(text_of(&stored, "seed"));
        identity(Some(seed), text_of(&stored, "name")).map_err(net)
    }

    fn save_identity(&self, value: &JsValue) -> Result<()> {
        let value = hub_store::Secret::new(value.clone());
        Ok(self.vault.save(IDENTITY_KEY, &value)?)
    }

    pub fn rename(&self, name: &str) -> Result<JsValue> {
        self.identity()?;
        let stored = self.vault.read(IDENTITY_KEY)?;
        let seed = stored.map(|stored| text_of(stored.expose(), "seed"));
        let renamed = object([("seed", js(seed)), ("name", js(name))]);
        self.save_identity(&renamed)?;
        Ok(identity_value(self.identity()?.public()))
    }

    pub fn get(&self, id: &str) -> Result<Project> {
        let row = one(
            self.sql,
            "SELECT p.*,v.document AS policy FROM shared_projects p JOIN shared_policies v ON \
             v.hash=p.policy_hash WHERE p.id=$1",
            &[id.into()],
        )?;
        let Some(row) = row else {
            return Err(ContractError::new(404, "Proyecto compartido inexistente").into());
        };
        let document =
            |name: &str| Ok::<_, Error>(row.json(name)?.cloned().unwrap_or(JsValue::Null));
        Ok(Project {
            id: text(&row, "id"),
            genesis: document("genesis")?,
            policy: document("policy")?,
            policy_hash: text(&row, "policy_hash"),
            enabled: flag(&row, "enabled"),
            conflict: row.text("conflict").map(str::to_owned),
        })
    }

    /// This hub as an active member; `write` refuses readers.
    pub fn member(&self, id: &str, write: bool) -> Result<Membership> {
        let project = self.get(id)?;
        let who = self.identity()?;
        let found = member(&project.policy, &who.public().id).cloned();
        let clean = project.conflict.as_deref().is_none_or(str::is_empty);
        let message = "Hay un conflicto de administración; revisalo antes de publicar";
        check(clean, message, 409)?;
        let message = "El acceso al proyecto venció o fue revocado; pedí una nueva invitación";
        check(active(found.as_ref(), self.now_ms), message, 403)?;
        let member = found.unwrap_or(JsValue::Null);
        if write {
            check(
                role(&member) != "reader",
                "El rol reader no puede publicar",
                403,
            )?;
        }
        Ok(Membership {
            project,
            who,
            member,
        })
    }

    /// Project keys of every epoch, by epoch id.
    pub fn keys(&self, project: &Project, who: &Identity) -> Result<JsValue> {
        let wrapped = field(&project.policy, "keys").get(&who.public().id);
        let Some(wrapped) = wrapped else {
            let message = "No hay claves de este proyecto para esta identidad";
            return Err(ContractError::new(403, message).into());
        };
        let purpose = format!("project-keys:{}", project.id);
        let keys = unseal(&envelope_of(wrapped), who, &purpose).map_err(net)?;
        let record = matches!(&keys, JsValue::Object(entries)
            if entries.iter().all(|(_, key)| key.as_str_units().is_some()));
        check(record, "Las claves del proyecto no son válidas", 422)?;
        Ok(keys)
    }

    fn open_recovery_phrase(
        &self,
        genesis: &JsValue,
        policy: &JsValue,
        who: &Identity,
    ) -> Result<Secret> {
        let Some(wrapped) = field(policy, "recovery_keys").get(&who.public().id) else {
            let message = "Falta la recuperación cifrada del owner";
            return Err(ContractError::new(422, message).into());
        };
        let purpose = format!("project-recovery:{}", text_of(genesis, "id"));
        let phrase = unseal(&envelope_of(wrapped), who, &purpose).map_err(net)?;
        let phrase = phrase.as_str_units().and_then(|text| text.to_utf8());
        let phrase = phrase.filter(|phrase| phrase.encode_utf16().count() <= 500);
        let Some(phrase) = phrase else {
            let message = "La frase de recuperación no es válida";
            return Err(ContractError::new(422, message).into());
        };
        let (words, root) = recovery(Some(&phrase)).map_err(net)?;
        belongs(genesis, &root)?;
        Ok(words)
    }

    /// Readable during a policy conflict, so that an owner can recover authority.
    pub fn recovery_phrase(&self, id: &str) -> Result<JsValue> {
        let project = self.get(id)?;
        let who = self.identity()?;
        let found = member(&project.policy, &who.public().id);
        let owner = active(found, self.now_ms) && found.is_some_and(|m| role(m) == "owner");
        let message = "Sólo los owners pueden ver la frase de recuperación";
        check(owner, message, 403)?;
        let phrase = self.open_recovery_phrase(&project.genesis, &project.policy, &who)?;
        Ok(object([("recovery_phrase", js(phrase.expose()))]))
    }

    pub fn create(&self, project_id: &str) -> Result<JsValue> {
        let entity = entities::require_writable(self.sql, project_id, Some("project"))?;
        let shared = exists(
            self.sql,
            "SELECT id FROM shared_projects WHERE id=$1",
            &[project_id.into()],
        )?;
        check(!shared, "El proyecto ya está compartido", 409)?;
        let me = self.identity()?;
        let (phrase, root) = recovery(None).map_err(net)?;
        let description = entity.data.some("description").map(to_text);
        let description = head(&description.unwrap_or_default(), 8000);
        let mut genesis = vec![
            ("id".into(), js(project_id)),
            ("title".into(), js(entity.title)),
            ("description".into(), JsValue::String(description)),
            ("recovery".into(), identity_value(root.public())),
            ("owner".into(), identity_value(me.public())),
            ("created_at".into(), js(self.now())),
        ];
        let proof = sign(&JsValue::Object(genesis.clone()), &root).map_err(net)?;
        genesis.push(("signature".into(), js(proof)));
        let genesis = JsValue::Object(genesis);
        let owner = member_value(me.public(), "owner", true, None, false);
        let none = JsValue::Object(Vec::new());
        let policy = self.make_policy(&genesis, None, vec![owner], &me, none, Some(&phrase))?;
        let packet = packet(genesis, vec![policy], Vec::new());
        self.import(&packet, false)?.answer()?;
        Ok(object([
            ("project_id", js(project_id)),
            ("recovery_phrase", js(phrase.expose())),
            ("identity", identity_value(me.public())),
        ]))
    }

    pub fn make_policy(
        &self,
        genesis: &JsValue,
        previous: Option<&JsValue>,
        members: Vec<JsValue>,
        signer: &Identity,
        old_keys: JsValue,
        phrase: Option<&Secret>,
    ) -> Result<JsValue> {
        let owned = members
            .iter()
            .any(|m| role(m) == "owner" && !truthy(m.get("revoked")));
        check(owned, "El proyecto necesita un owner", 422)?;
        let project = text_of(genesis, "id");
        let root = identity_of(field(genesis, "recovery"));
        let epoch = new_id();
        let mut keys = Data::new(Some(&old_keys));
        keys.set(&epoch, random_key().map_err(net)?.expose());
        let purpose = format!("project-keys:{project}");
        let recipients = members
            .iter()
            .filter(|m| active(Some(m), self.now_ms))
            .map(|m| identity_of(field(m, "identity")))
            .chain([root.clone()]);
        let mut envelopes = Data::default();
        for recipient in recipients {
            let wrapped = seal(keys.value(), &recipient, &purpose).map_err(net)?;
            envelopes.put(recipient.id.as_str().into(), envelope_value(&wrapped));
        }
        let signer_id = &signer.public().id;
        let checkpoints = *signer_id == root.id
            || previous
                .and_then(|previous| member(previous, signer_id))
                .is_some_and(|m| role(m) == "owner");
        let stored = previous.and_then(|previous| previous.get("recovery_keys"));
        let mut recovery_keys = stored.cloned();
        let phrase = match (phrase, previous) {
            (Some(phrase), _) => Some(phrase.clone()),
            (None, Some(previous)) if checkpoints => {
                Some(self.open_recovery_phrase(genesis, previous, signer)?)
            }
            _ => None,
        };
        if let Some(phrase) = phrase {
            let (words, identity) = recovery(Some(phrase.expose())).map_err(net)?;
            belongs(genesis, &identity)?;
            let purpose = format!("project-recovery:{project}");
            let mut wrapped = Data::default();
            let owners = members
                .iter()
                .filter(|m| active(Some(m), self.now_ms) && role(m) == "owner");
            for owner in owners {
                let owner = identity_of(field(owner, "identity"));
                let envelope = seal(&js(words.expose()), &owner, &purpose).map_err(net)?;
                wrapped.put(owner.id.as_str().into(), envelope_value(&envelope));
            }
            recovery_keys = Some(wrapped.into_value());
        }
        let Some(recovery_keys) = recovery_keys else {
            let message = "La política requiere recuperación cifrada";
            return Err(ContractError::new(422, message).into());
        };
        let mut history: Vec<String> = previous
            .map(|previous| items(previous, "history"))
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_str_units().map(|id| id.to_string_lossy()))
            .collect();
        if previous.is_some() && checkpoints {
            let rows = self.sql.query(
                "SELECT id FROM shared_events WHERE project_id=$1 ORDER BY id",
                &[project.as_str().into()],
            )?;
            history.extend(texts(&rows, "id"));
        }
        history.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        history.dedup();
        let revision = match previous.map(|previous| field(previous, "revision")) {
            Some(JsValue::Number(revision)) => revision + 1.0,
            _ => 0.0,
        };
        let parent = previous.map(digest);
        let mut body = vec![
            ("project".into(), js(project)),
            ("revision".into(), JsValue::Number(revision)),
            ("parent".into(), js(parent)),
            ("issuer".into(), js(signer_id.as_str())),
            ("epoch".into(), js(epoch)),
            ("created_at".into(), js(self.now())),
            ("members".into(), JsValue::Array(members)),
            ("keys".into(), envelopes.into_value()),
            ("recovery_keys".into(), recovery_keys),
            ("history".into(), js(history)),
            ("supersedes".into(), JsValue::Array(Vec::new())),
        ];
        let proof = sign(&JsValue::Object(body.clone()), signer).map_err(net)?;
        body.push(("signature".into(), js(proof)));
        Ok(JsValue::Object(body))
    }

    /// The chain of the current policy, with every other stored policy as proof.
    pub fn invitation(&self, project_id: &str) -> Result<JsValue> {
        let project = self.get(project_id)?;
        let mut policies = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut current = Some(project.policy_hash.clone()).filter(|hash| !hash.is_empty());
        while let Some(hash) = current {
            check(!seen.contains(&hash), "Ciclo en permisos", 422)?;
            seen.push(hash.clone());
            let row = one(
                self.sql,
                "SELECT document FROM shared_policies WHERE hash=$1 AND project_id=$2",
                &[hash.into(), project_id.into()],
            )?;
            let document = row.as_ref().map(|row| row.json("document")).transpose()?;
            let Some(document) = document.flatten() else {
                return Err(ContractError::new(422, "Cadena de permisos incompleta").into());
            };
            current = Some(text_of(document, "parent")).filter(|parent| !parent.is_empty());
            policies.insert(0, document.clone());
        }
        let rows = self.sql.query(
            "SELECT document FROM shared_policies WHERE project_id=$1 ORDER BY revision,hash",
            &[project_id.into()],
        )?;
        let mut proofs = Vec::new();
        for row in &rows {
            if let Some(document) = row.json("document")?
                && !seen.contains(&digest(document))
            {
                proofs.push(document.clone());
            }
        }
        Ok(packet(project.genesis, policies, proofs))
    }

    /// Verifies a whole invitation and stores what it adds. `recovered` waives that it names this
    /// identity.
    pub fn import(&self, packet: &JsValue, recovered: bool) -> Result<Imported> {
        validate_invitation(packet).map_err(net)?;
        let genesis = field(packet, "genesis");
        let recovery = identity_of(field(genesis, "recovery"));
        let proof = text_of(genesis, "signature");
        let signed = verify(&unsigned(genesis), &proof, &recovery);
        check(signed, "Identidad del proyecto inválida", 403)?;
        let policies = items(packet, "policies");
        let mut previous = None;
        for policy in policies {
            validate(genesis, policy, previous, self.now_ms)?;
            previous = Some(policy);
        }
        let mut verified: Vec<(String, &JsValue)> = Vec::new();
        for policy in policies {
            keep(&mut verified, policy);
        }
        let mut proofs: Vec<&JsValue> = items(packet, "proofs").iter().collect();
        proofs.sort_by(|a, b| number(a, "revision").total_cmp(&number(b, "revision")));
        for proof in proofs {
            let parent = text_of(proof, "parent");
            let found = verified.iter().find(|(hash, _)| *hash == parent);
            let found = found.map(|(_, policy)| *policy);
            let chained = parent.is_empty() || found.is_some();
            check(chained, "Falta la cadena de una rama histórica", 422)?;
            validate(genesis, proof, found, self.now_ms)?;
            keep(&mut verified, proof);
        }
        let Some(latest) = previous else {
            return Err(ContractError::new(422, "Falta owner").into());
        };
        let me = self.identity()?;
        let mine = member(latest, &me.public().id);
        let message = "La invitación pertenece a otra identidad";
        check(recovered || mine.is_some(), message, 403)?;
        let project = text_of(genesis, "id");
        let latest_hash = digest(latest);
        let existing = one(
            self.sql,
            "SELECT genesis,policy_hash FROM shared_projects WHERE id=$1",
            &[project.as_str().into()],
        )?;
        if let Some(existing) = existing {
            let stored = existing.json("genesis")?.map(digest);
            let message = "Otro proyecto usa este identificador";
            check(stored == Some(digest(genesis)), message, 409)?;
            let current = self.get(&project)?;
            let resolves = text_of(latest, "issuer") == recovery.id
                && lists(latest, "supersedes", &current.policy_hash);
            let known = self.invitation(&project)?;
            let older = current.policy_hash == latest_hash
                || items(&known, "policies").iter().any(|policy| {
                    text_of(policy, "parent") == latest_hash
                        || lists(policy, "supersedes", &latest_hash)
                });
            if !resolves && older {
                return Ok(Imported::Unchanged { project });
            }
            let clean = current.conflict.as_deref().is_none_or(str::is_empty);
            let message = "Conflicto de administración pendiente de recuperación";
            check(clean || resolves, message, 409)?;
            let extends = policies.iter().any(|p| digest(p) == current.policy_hash);
            if !extends && !resolves {
                self.store_policies(&project, &verified)?;
                self.sql.query(
                    "UPDATE shared_projects SET conflict=$2 WHERE id=$1",
                    &[project.as_str().into(), DIVERGED.into()],
                )?;
                return Ok(Imported::Diverged);
            }
        }
        let entity = one(
            self.sql,
            "SELECT kind FROM entities WHERE id=$1",
            &[project.as_str().into()],
        )?;
        let free = entity
            .as_ref()
            .is_none_or(|row| text(row, "kind") == "project");
        check(free, "El identificador ya pertenece a otra entidad", 409)?;
        if entity.is_none() {
            let data = object([
                ("description", field(genesis, "description").clone()),
                ("remote_processing", JsValue::Bool(false)),
            ]);
            self.sql.query(
                "INSERT INTO entities(id,kind,title,data) VALUES($1,'project',$2,$3)",
                &[
                    project.as_str().into(),
                    text_of(genesis, "title").into(),
                    Param::Json(data),
                ],
            )?;
        }
        self.sql.query(
            "INSERT INTO shared_projects(id,genesis,policy_hash) VALUES($1,$2,$3)\n        ON \
             CONFLICT(id) DO UPDATE SET \
             policy_hash=excluded.policy_hash,conflict=NULL,updated_at=now()",
            &[
                project.as_str().into(),
                Param::Json(genesis.clone()),
                latest_hash.into(),
            ],
        )?;
        self.store_policies(&project, &verified)?;
        let role = mine.map_or(JsValue::Null, |m| field(m, "role").clone());
        Ok(Imported::Applied { project, role })
    }

    fn store_policies(&self, project: &str, policies: &[(String, &JsValue)]) -> Result<()> {
        for (hash, policy) in policies {
            self.sql.query(
                "INSERT INTO shared_policies(hash,project_id,revision,document) \
                 VALUES($1,$2,$3,$4) ON CONFLICT(hash) DO NOTHING",
                &[
                    hash.as_str().into(),
                    project.into(),
                    Param::Number(number(policy, "revision")),
                    Param::Json((*policy).clone()),
                ],
            )?;
        }
        Ok(())
    }

    /// Adds, renews or revokes a member and returns the invitation for them.
    pub fn change_member(
        &self,
        project_id: &str,
        target: &InterhubPeerIdentity,
        new_role: &str,
        invite: bool,
        revoke: bool,
    ) -> Result<JsValue> {
        let Membership {
            project,
            who,
            member: mine,
        } = self.member(project_id, false)?;
        let delegated = truthy(mine.get("invite")) && !revoke && new_role != "owner" && !invite;
        let allowed = role(&mine) == "owner" || delegated;
        check(allowed, "No podés conceder estos permisos", 403)?;
        let mut members: Vec<JsValue> = items(&project.policy, "members")
            .iter()
            .filter(|m| member_id(m) != target.id)
            .cloned()
            .collect();
        let expires = (new_role != "owner")
            .then(|| iso_string(self.now_ms.saturating_add(LEASE_MS)))
            .flatten();
        members.push(member_value(target, new_role, invite, expires, revoke));
        let keys = self.keys(&project, &self.identity()?)?;
        let next = self.make_policy(
            &project.genesis,
            Some(&project.policy),
            members,
            &who,
            keys,
            None,
        )?;
        let packet = appended(self.invitation(project_id)?, next);
        self.import(&packet, false)?.answer()?;
        Ok(packet)
    }

    /// Without a phrase the invitation has to name this identity; with it, this hub recovers the
    /// project as an owner.
    pub fn join(&self, raw: &JsValue, phrase: Option<&str>) -> Result<Imported> {
        let Some(phrase) = phrase.filter(|phrase| !phrase.is_empty()) else {
            return self.import(raw, false);
        };
        validate_invitation(raw).map_err(net)?;
        let genesis = field(raw, "genesis");
        let (_, root) = recovery(Some(phrase)).map_err(net)?;
        belongs(genesis, &root)?;
        self.import(raw, true)?.answer()?;
        let project = text_of(genesis, "id");
        self.recover(&project, phrase)?;
        Ok(Imported::Applied {
            project,
            role: js("owner"),
        })
    }

    /// Extends a lease past its half. `false` when nothing was due.
    pub fn renew(&self, project_id: &str, member_hub: &str) -> Result<bool> {
        let project = self.get(project_id)?;
        let target = member(&project.policy, member_hub);
        let message = "El acceso venció; necesita nueva invitación";
        check(active(target, self.now_ms), message, 403)?;
        let Some(target) = target else {
            return Ok(false);
        };
        let fresh = time(target, "expires_at")
            .is_some_and(|expires| expires > self.now_ms.saturating_add(LEASE_MS / 2));
        if role(target) == "owner" || fresh {
            return Ok(false);
        }
        let identity = identity_of(field(target, "identity"));
        let invite = truthy(target.get("invite"));
        self.change_member(project_id, &identity, &role(target), invite, false)?;
        Ok(true)
    }

    /// Makes this hub an owner with the authority of the recovery phrase, over every stored branch.
    pub fn recover(&self, project_id: &str, phrase: &str) -> Result<JsValue> {
        let (words, root) = recovery(Some(phrase)).map_err(net)?;
        let project = self.get(project_id)?;
        let who = self.identity()?;
        belongs(&project.genesis, &root)?;
        let mut members: Vec<JsValue> = items(&project.policy, "members")
            .iter()
            .filter(|m| member_id(m) != who.public().id)
            .cloned()
            .collect();
        members.push(member_value(who.public(), "owner", true, None, false));
        let mut keys = Data::new(Some(&self.keys(&project, &root)?));
        let rows = self.sql.query(
            "SELECT hash,document FROM shared_policies WHERE project_id=$1",
            &[project_id.into()],
        )?;
        let purpose = format!("project-keys:{project_id}");
        for row in &rows {
            let document = row.json("document")?;
            let wrapped = document.and_then(|d| field(d, "keys").get(&root.public().id));
            if let Some(wrapped) = wrapped {
                keys.assign(&unseal(&envelope_of(wrapped), &root, &purpose).map_err(net)?);
            }
        }
        let next = self.make_policy(
            &project.genesis,
            Some(&project.policy),
            members,
            &root,
            keys.into_value(),
            Some(&words),
        )?;
        let mut next = Data::new(Some(&unsigned(&next)));
        next.set("supersedes", texts(&rows, "hash"));
        let proof = sign(next.value(), &root).map_err(net)?;
        next.set("signature", proof);
        let packet = appended(self.invitation(project_id)?, next.into_value());
        self.import(&packet, false)?.answer()?;
        self.sql.query(
            "UPDATE shared_projects SET conflict=NULL WHERE id=$1",
            &[project_id.into()],
        )?;
        Ok(object([
            ("project_id", js(project_id)),
            ("role", js("owner")),
        ]))
    }

    pub fn needs_local_folder(&self, project_id: &str) -> Result<bool> {
        let entity = one(
            self.sql,
            "SELECT data FROM entities WHERE id=$1 AND kind='project' AND data->>'merged_into' IS \
             NULL",
            &[project_id.into()],
        )?;
        let Some(entity) = entity else {
            return Ok(true);
        };
        let data = Data::new(entity.json("data")?);
        Ok(!matches!(data.get("folders"), Some(JsValue::Array(folders)) if !folders.is_empty()))
    }

    /// The folder to associate once joined, when one was chosen.
    pub fn prepare_local_folder(
        &self,
        project_id: &str,
        raw: Option<&str>,
    ) -> Result<Option<String>> {
        let raw = raw.filter(|raw| !raw.is_empty());
        let chosen = raw.is_some() || !self.needs_local_folder(project_id)?;
        let message = "Elige la carpeta local del proyecto compartido";
        check(chosen, message, 422)?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let folder: String = parse(&FOLDER, Some(&Value::String(raw.to_owned())))?;
        let resolved = hub_js::path::resolve(Path::new(&folder))?;
        let folder = normalize_path(&resolved.to_string_lossy());
        let directory = std::fs::metadata(&folder).is_ok_and(|details| details.is_dir());
        let message = "La carpeta local no existe o no es un directorio";
        check(directory, message, 422)?;
        let projects = self.sql.query(
            "SELECT id,title,data FROM entities WHERE kind='project' AND data->>'merged_into' IS \
             NULL AND json_type(data,'$.folders')='array'",
            &[],
        )?;
        for project in &projects {
            let id = text(project, "id");
            if id == project_id {
                continue;
            }
            let folders = Data::new(project.json("data")?).strings("folders");
            if folders
                .iter()
                .any(|other| same_path(&normalize_path(other), &folder))
            {
                let title = text(project, "title");
                let message = format!("La carpeta local ya pertenece al proyecto «{title}» ({id})");
                return Err(ContractError::new(409, message).into());
            }
        }
        Ok(Some(folder))
    }

    pub fn associate_local_folder(
        &self,
        project_id: &str,
        folder: &str,
        actor: &str,
    ) -> Result<()> {
        let entity = entities::require_writable(self.sql, project_id, Some("project"))?;
        let mut folders = entity.data.strings("folders");
        if folders
            .iter()
            .any(|other| same_path(&normalize_path(other), folder))
        {
            return Ok(());
        }
        folders.push(folder.to_owned());
        let change = json!({ "data": { "folders": folders } });
        entities::update(self.sql, project_id, Some(&change), actor)?;
        Ok(())
    }

    /// `raw` is an invitation code or the invitation itself.
    pub fn accept_invitation(
        &self,
        raw: &JsValue,
        folder: Option<&str>,
        phrase: Option<&str>,
        actor: &str,
    ) -> Result<Imported> {
        let packet = match raw.as_str_units() {
            Some(code) => decode_invitation(&Secret::new(code.to_string_lossy())).map_err(net)?,
            None => raw.clone(),
        };
        validate_invitation(&packet).map_err(net)?;
        let project = text_of(field(&packet, "genesis"), "id");
        let prepared = self.prepare_local_folder(&project, folder)?;
        let result = self.join(&packet, phrase)?;
        if let (Some(folder), Some(project)) = (prepared, result.project()) {
            self.associate_local_folder(project, &folder, actor)?;
        }
        Ok(result)
    }
}

fn belongs(genesis: &JsValue, root: &Identity) -> Result<()> {
    let owned = root.public().id == text_of(field(genesis, "recovery"), "id");
    Ok(check(owned, "La frase no pertenece al proyecto", 403)?)
}

fn number(value: &JsValue, key: &str) -> f64 {
    match value.get(key) {
        Some(JsValue::Number(number)) => *number,
        _ => 0.0,
    }
}

fn lists(value: &JsValue, key: &str, wanted: &str) -> bool {
    let wanted = js(wanted);
    items(value, key).contains(&wanted)
}

fn keep<'a>(verified: &mut Vec<(String, &'a JsValue)>, policy: &'a JsValue) {
    let hash = digest(policy);
    match verified.iter_mut().find(|(known, _)| *known == hash) {
        Some(entry) => entry.1 = policy,
        None => verified.push((hash, policy)),
    }
}

pub(crate) fn envelope_of(value: &JsValue) -> Envelope {
    Envelope {
        enc: text_of(value, "enc"),
        ciphertext: text_of(value, "ciphertext"),
    }
}

pub(crate) fn envelope_value(envelope: &Envelope) -> JsValue {
    object([
        ("enc", js(envelope.enc.as_str())),
        ("ciphertext", js(envelope.ciphertext.as_str())),
    ])
}

/// A member in the property order of its schema.
fn member_value(
    identity: &InterhubPeerIdentity,
    role: &str,
    invite: bool,
    expires_at: Option<String>,
    revoked: bool,
) -> JsValue {
    object([
        ("identity", identity_value(identity)),
        ("role", js(role)),
        ("invite", JsValue::Bool(invite)),
        ("expires_at", js(expires_at)),
        ("revoked", JsValue::Bool(revoked)),
    ])
}

fn packet(genesis: JsValue, policies: Vec<JsValue>, proofs: Vec<JsValue>) -> JsValue {
    object([
        ("format", js("agenthub-invitation-v1")),
        ("genesis", genesis),
        ("policies", JsValue::Array(policies)),
        ("proofs", JsValue::Array(proofs)),
    ])
}

fn appended(mut packet: JsValue, policy: JsValue) -> JsValue {
    if let JsValue::Object(entries) = &mut packet {
        for (key, value) in entries {
            if *key == "policies".into()
                && let JsValue::Array(policies) = value
            {
                policies.push(policy);
                break;
            }
        }
    }
    packet
}
