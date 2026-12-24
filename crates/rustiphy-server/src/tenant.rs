//! Organizations and everything they own, in a store of its own: losing or
//! rebuilding a code index never touches accounts. Every call names the
//! organization it is about, and each change is one transaction, so a quota
//! checked in it cannot be passed by a concurrent request.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{
    CompactionMode, Database, ReadableDatabase, ReadableTable, TableDefinition, TableError,
    WriteTransaction,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::crypto::{hex, random_hex, same, sha256};
use crate::error::AppError;
use crate::plan::{Edition, Plan, QuotaError, Resource};

type Table = TableDefinition<'static, &'static str, &'static [u8]>;

/// slug -> [`Org`]
const ORGS: Table = TableDefinition::new("orgs");
/// key id -> [`ApiKey`]
const KEYS: Table = TableDefinition::new("api_keys");
/// integration id -> [`Integration`]
const INTEGRATIONS: Table = TableDefinition::new("integrations");
/// slug -> [`Usage`]
const USAGE: Table = TableDefinition::new("usage");
/// `org NUL sequence` -> [`Audit`]
const AUDIT: Table = TableDefinition::new("audit");
/// `provider NUL event id` -> time it was applied
const BILLING_EVENTS: Table = TableDefinition::new("billing_events");
const TABLES: [Table; 6] = [ORGS, KEYS, INTEGRATIONS, USAGE, AUDIT, BILLING_EVENTS];

/// Audit entries kept per organization.
const AUDIT_KEPT: u64 = 500;
const KEY_PREFIX: &str = "rsk_";
const DAY: u64 = 86_400;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Org {
    pub slug: String,
    pub plan: Plan,
    /// A payment failed: data stays, hosted queries and syncs stop.
    pub suspended: bool,
    pub members: BTreeMap<String, Role>,
    pub workspaces: BTreeMap<String, Workspace>,
    /// Time of the last billing event applied, so that a late one is ignored.
    pub billed_at: u64,
    /// Subscription the plan comes from, for providers that name it.
    pub subscription: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workspace {
    pub repos: BTreeMap<String, Repo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub remote: String,
    pub branch: String,
    pub sync: SyncState,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncState {
    pub status: SyncStatus,
    /// Commit the index describes; `None` until a first sync succeeds.
    pub commit: Option<String>,
    pub at: u64,
    pub detail: String,
    /// Syncs finished so far, failures included.
    pub runs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStatus {
    #[default]
    Never,
    Queued,
    Running,
    Ok,
    Failed,
}

impl SyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never synced",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }
}

/// Ordered: each role can do what the previous ones can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sees the state of the organization.
    Readonly,
    /// Also starts syncs.
    Developer,
    /// Also manages everything but owners.
    Admin,
    Owner,
}

impl Role {
    pub const ALL: [Self; 4] = [Self::Readonly, Self::Developer, Self::Admin, Self::Owner];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Readonly => "readonly",
            Self::Developer => "developer",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
}

/// What an API key may do. None implies another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    /// Query code over MCP and read sync states.
    Read,
    /// Start syncs.
    Sync,
    /// Sign in to the admin pages.
    Admin,
}

impl Permission {
    pub const ALL: [Self; 3] = [Self::Read, Self::Sync, Self::Admin];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Sync => "sync",
            Self::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub org: String,
    pub salt: String,
    /// SHA-256 of the salt and the 256-bit random secret.
    pub hash: String,
    #[serde(flatten)]
    pub grant: Grant,
    pub expires: Option<u64>,
}

/// What a key opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub name: String,
    pub permissions: BTreeSet<Permission>,
    /// `None` opens every workspace of the organization.
    pub workspace: Option<String>,
    /// `None` opens every repository of `workspace`.
    pub repos: Option<BTreeSet<String>>,
}

impl ApiKey {
    pub fn is_active(&self) -> bool {
        self.expires.is_none_or(|at| at > now())
    }

    pub fn sees(&self, workspace: &str, repo: &str) -> bool {
        self.grant
            .workspace
            .as_deref()
            .is_none_or(|w| w == workspace)
            && self.grant.repos.as_ref().is_none_or(|r| r.contains(repo))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHost {
    Github,
    Gitlab,
}

impl GitHost {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitlab => "gitlab",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Github, Self::Gitlab]
            .into_iter()
            .find(|h| h.as_str() == name)
    }
}

/// A webhook sender. Its secret is derived from the master key, not stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub org: String,
    pub host: GitHost,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub mcp_calls: u64,
    pub tokens_saved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Audit {
    pub at: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub outcome: String,
}

/// A repository of a workspace of an organization.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoKey {
    pub org: String,
    pub workspace: String,
    pub repo: String,
}

impl std::fmt::Display for RepoKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.org, self.workspace, self.repo)
    }
}

/// What a payment provider reported.
#[derive(Debug, Clone)]
pub struct BillingEvent {
    pub id: String,
    pub org: String,
    pub subscription: Option<String>,
    pub at: u64,
    pub change: BillingChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingChange {
    Active(Plan),
    PaymentFailed,
    Canceled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingOutcome {
    Applied,
    /// The event was already applied.
    Duplicate,
    /// A more recent event was applied first.
    Stale,
    /// The end of a subscription another one has replaced.
    Superseded,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Names are folder names too: lowercase and without dots, so that two of them
/// never meet on a case-insensitive disk and none can climb out of its parent.
pub fn is_slug(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

fn slug(kind: &str, name: &str) -> Result<(), AppError> {
    if is_slug(name) {
        return Ok(());
    }
    Err(AppError::Invalid(format!(
        "a {kind} name holds 1 to 64 lowercase letters, digits, '-' and '_', and starts with a letter or digit"
    )))
}

impl Org {
    fn repos(&self) -> impl Iterator<Item = &Repo> {
        self.workspaces.values().flat_map(|w| w.repos.values())
    }

    pub fn repo(&self, key: &RepoKey) -> Result<&Repo, AppError> {
        self.workspaces
            .get(&key.workspace)
            .and_then(|w| w.repos.get(&key.repo))
            .ok_or(AppError::NotFound("repository"))
    }

    /// Whether hosted queries and syncs are open to it.
    pub fn check_service(&self, edition: Edition) -> Result<(), AppError> {
        if self.suspended {
            return Err(AppError::Suspended);
        }
        if !edition.hosts(self.plan) {
            return Err(AppError::PlanRequired);
        }
        Ok(())
    }
}

/// What an organization uses of each limited resource.
#[derive(Debug, Clone, Copy)]
pub struct Used {
    pub resource: Resource,
    pub used: usize,
    pub limit: Option<usize>,
}

/// Reads and writes of one transaction.
struct Tx<'a>(&'a WriteTransaction);

impl Tx<'_> {
    fn get<T: DeserializeOwned>(&self, table: Table, key: &str) -> Result<Option<T>, AppError> {
        let table = self.0.open_table(table)?;
        let found = table.get(key)?;
        Ok(match found {
            Some(raw) => Some(serde_json::from_slice(raw.value())?),
            None => None,
        })
    }

    fn put(&self, table: Table, key: &str, value: &impl Serialize) -> Result<(), AppError> {
        let raw = serde_json::to_vec(value)?;
        self.0.open_table(table)?.insert(key, raw.as_slice())?;
        Ok(())
    }

    fn remove(&self, table: Table, key: &str) -> Result<(), AppError> {
        self.0.open_table(table)?.remove(key)?;
        Ok(())
    }

    fn all<T: DeserializeOwned>(&self, table: Table) -> Result<Vec<T>, AppError> {
        collect(&self.0.open_table(table)?)
    }

    fn org(&self, slug: &str) -> Result<Org, AppError> {
        self.get(ORGS, slug)?
            .ok_or(AppError::NotFound("organization"))
    }

    fn put_org(&self, org: &Org) -> Result<(), AppError> {
        self.put(ORGS, &org.slug, org)
    }

    fn key(&self, org: &str, id: &str) -> Result<ApiKey, AppError> {
        self.get::<ApiKey>(KEYS, id)?
            .filter(|k| k.org == org)
            .ok_or(AppError::NotFound("API key"))
    }

    fn audit(
        &self,
        org: &str,
        actor: &str,
        action: &str,
        target: &str,
        outcome: &str,
    ) -> Result<(), AppError> {
        let mut table = self.0.open_table(AUDIT)?;
        let (from, to) = (format!("{org}\0"), format!("{org}\x01"));
        let last = match table.range(from.as_str()..to.as_str())?.next_back() {
            Some(entry) => entry?.0.value()[from.len()..].parse().unwrap_or(0),
            None => 0u64,
        };
        let entry = Audit {
            at: now(),
            actor: actor.to_owned(),
            action: action.to_owned(),
            target: target.to_owned(),
            outcome: outcome.to_owned(),
        };
        let next = last + 1;
        table.insert(
            format!("{from}{next:020}").as_str(),
            serde_json::to_vec(&entry)?.as_slice(),
        )?;
        if next > AUDIT_KEPT {
            table.remove(format!("{from}{:020}", next - AUDIT_KEPT).as_str())?;
        }
        Ok(())
    }
}

fn collect<T: DeserializeOwned>(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Vec<T>, AppError> {
    let mut out = Vec::new();
    for entry in table.iter()? {
        out.push(serde_json::from_slice(entry?.1.value())?);
    }
    Ok(out)
}

pub struct Store {
    db: Database,
    edition: Edition,
}

impl Store {
    pub fn open(path: &Path, edition: Edition) -> Result<Self, AppError> {
        let mut db = Database::create(path)?;
        let txn = db.begin_write()?;
        for table in TABLES {
            txn.open_table(table)?;
        }
        txn.commit()?;
        db.compact(CompactionMode::Balanced)?;
        Ok(Self { db, edition })
    }

    fn update<T>(&self, f: impl FnOnce(&Tx<'_>) -> Result<T, AppError>) -> Result<T, AppError> {
        let txn = self.db.begin_write()?;
        // An error drops the transaction, which undoes it.
        let out = f(&Tx(&txn))?;
        txn.commit()?;
        Ok(out)
    }

    fn get<T: DeserializeOwned>(&self, table: Table, key: &str) -> Result<Option<T>, AppError> {
        let table = self.db.begin_read()?.open_table(table)?;
        let found = table.get(key)?;
        Ok(match found {
            Some(raw) => Some(serde_json::from_slice(raw.value())?),
            None => None,
        })
    }

    fn all<T: DeserializeOwned>(&self, table: Table) -> Result<Vec<T>, AppError> {
        collect(&self.db.begin_read()?.open_table(table)?)
    }

    /// Whether the store answers.
    pub fn is_ready(&self) -> bool {
        self.db
            .begin_read()
            .map_err(AppError::from)
            .and_then(|t| t.open_table(ORGS).map_err(|e: TableError| e.into()))
            .is_ok()
    }

    /// Refuses when one more of `resource` would pass the plan.
    fn room(&self, org: &Org, resource: Resource, used: usize) -> Result<(), AppError> {
        match self.edition.limit(org.plan, resource) {
            Some(limit) if used >= limit => Err(QuotaError {
                resource,
                used,
                limit,
                plan: org.plan,
            }
            .into()),
            _ => Ok(()),
        }
    }

    pub fn org(&self, slug: &str) -> Result<Org, AppError> {
        self.get(ORGS, slug)?
            .ok_or(AppError::NotFound("organization"))
    }

    pub fn orgs(&self) -> Result<Vec<Org>, AppError> {
        self.all(ORGS)
    }

    pub fn create_org(&self, name: &str, owner: &str, plan: Plan) -> Result<(), AppError> {
        slug("organization", name)?;
        let owner = email(owner)?;
        self.update(|tx| {
            if tx.get::<Org>(ORGS, name)?.is_some() {
                return Err(AppError::Exists(format!("organization {name}")));
            }
            tx.put_org(&Org {
                slug: name.to_owned(),
                plan,
                suspended: false,
                members: [(owner.clone(), Role::Owner)].into(),
                workspaces: BTreeMap::new(),
                billed_at: 0,
                subscription: None,
            })?;
            tx.audit(
                name,
                "operator",
                "create organization",
                &owner,
                plan.as_str(),
            )
        })
    }

    /// One change of an organization and its audit entry.
    fn change<T>(
        &self,
        org: &str,
        actor: &str,
        action: &str,
        target: &str,
        f: impl FnOnce(&Tx<'_>, &mut Org) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        self.update(|tx| {
            let mut found = tx.org(org)?;
            let out = f(tx, &mut found)?;
            tx.put_org(&found)?;
            tx.audit(org, actor, action, target, "ok")?;
            Ok(out)
        })
    }

    /// The operator's manual equivalent of a billing event.
    pub fn set_plan(
        &self,
        org: &str,
        actor: &str,
        plan: Plan,
        suspended: bool,
    ) -> Result<(), AppError> {
        self.change(org, actor, "set plan", plan.as_str(), |_, o| {
            o.plan = plan;
            o.suspended = suspended;
            Ok(())
        })
    }

    /// Adds a member, or changes the role of an existing one. `by` is the role
    /// of who asks: only owners make or unmake owners.
    pub fn set_member(
        &self,
        org: &str,
        actor: &str,
        by: Role,
        member: &str,
        role: Role,
    ) -> Result<(), AppError> {
        let member = email(member)?;
        let target = format!("{member} as {}", role.as_str());
        self.change(org, actor, "set member", &target, |_, o| {
            let current = o.members.get(&member).copied();
            if by != Role::Owner && (role == Role::Owner || current == Some(Role::Owner)) {
                return Err(AppError::Forbidden("only an owner manages owners"));
            }
            if current.is_none() {
                self.room(o, Resource::Members, o.members.len())?;
            }
            o.members.insert(member.clone(), role);
            keep_an_owner(o)
        })
    }

    pub fn remove_member(
        &self,
        org: &str,
        actor: &str,
        by: Role,
        member: &str,
    ) -> Result<(), AppError> {
        self.change(org, actor, "remove member", member, |_, o| {
            match o.members.remove(member) {
                None => Err(AppError::NotFound("member")),
                Some(Role::Owner) if by != Role::Owner => {
                    Err(AppError::Forbidden("only an owner manages owners"))
                }
                Some(_) => keep_an_owner(o),
            }
        })
    }

    /// Role of someone an identity provider vouches for, who joins with `role`
    /// the first time if a seat is left.
    pub fn sign_in(&self, org: &str, member: &str, role: Role) -> Result<Role, AppError> {
        let member = email(member)?;
        if let Some(role) = self.org(org)?.members.get(&member) {
            return Ok(*role);
        }
        self.change(org, &member, "join through SSO", role.as_str(), |_, o| {
            self.room(o, Resource::Members, o.members.len())?;
            Ok(*o.members.entry(member.clone()).or_insert(role))
        })
    }

    pub fn add_workspace(&self, org: &str, actor: &str, name: &str) -> Result<(), AppError> {
        slug("workspace", name)?;
        self.change(org, actor, "add workspace", name, |_, o| {
            if o.workspaces.contains_key(name) {
                return Err(AppError::Exists(format!("workspace {name}")));
            }
            self.room(o, Resource::Workspaces, o.workspaces.len())?;
            o.workspaces.insert(name.to_owned(), Workspace::default());
            Ok(())
        })
    }

    /// Also revokes the keys limited to it: they must not open a namesake.
    pub fn remove_workspace(&self, org: &str, actor: &str, name: &str) -> Result<(), AppError> {
        self.change(org, actor, "remove workspace", name, |tx, o| {
            o.workspaces
                .remove(name)
                .ok_or(AppError::NotFound("workspace"))?;
            for key in tx.all::<ApiKey>(KEYS)? {
                if key.org == org && key.grant.workspace.as_deref() == Some(name) {
                    tx.remove(KEYS, &key.id)?;
                }
            }
            Ok(())
        })
    }

    /// `remote` must have been checked by [`crate::git::check_remote`].
    pub fn add_repo(
        &self,
        key: &RepoKey,
        actor: &str,
        remote: &str,
        branch: &str,
    ) -> Result<(), AppError> {
        slug("repository", &key.repo)?;
        self.change(
            &key.org,
            actor,
            "add repository",
            &key.to_string(),
            |_, o| {
                self.room(o, Resource::Repos, o.repos().count())?;
                let ws = o
                    .workspaces
                    .get_mut(&key.workspace)
                    .ok_or(AppError::NotFound("workspace"))?;
                if ws.repos.contains_key(&key.repo) {
                    return Err(AppError::Exists(format!("repository {}", key.repo)));
                }
                ws.repos.insert(
                    key.repo.clone(),
                    Repo {
                        remote: remote.to_owned(),
                        branch: branch.to_owned(),
                        sync: SyncState::default(),
                    },
                );
                Ok(())
            },
        )
    }

    /// Also takes it out of the keys limited to it: they must not open a namesake.
    pub fn remove_repo(&self, key: &RepoKey, actor: &str) -> Result<(), AppError> {
        self.change(
            &key.org,
            actor,
            "remove repository",
            &key.to_string(),
            |tx, o| {
                o.workspaces
                    .get_mut(&key.workspace)
                    .and_then(|w| w.repos.remove(&key.repo))
                    .ok_or(AppError::NotFound("repository"))?;
                for mut k in tx.all::<ApiKey>(KEYS)? {
                    let here =
                        k.org == key.org && k.grant.workspace.as_ref() == Some(&key.workspace);
                    if here && k.grant.repos.as_mut().is_some_and(|r| r.remove(&key.repo)) {
                        tx.put(KEYS, &k.id, &k)?;
                    }
                }
                Ok(())
            },
        )
    }

    /// Creates a key and returns the only copy of its token. `by` is the role
    /// of who asks.
    pub fn create_key(
        &self,
        org: &str,
        actor: &str,
        by: Role,
        grant: Grant,
        days: Option<u64>,
    ) -> Result<String, AppError> {
        owner_holds_admin_keys(by, &grant)?;
        if grant.name.trim().is_empty() || grant.name.len() > 100 {
            return Err(AppError::invalid("name the key, in at most 100 characters"));
        }
        if grant.permissions.is_empty() {
            return Err(AppError::invalid("give the key at least one permission"));
        }
        if grant.permissions.contains(&Permission::Admin) && grant.workspace.is_some() {
            return Err(AppError::invalid(
                "an admin key manages the whole organization: it cannot be limited to a workspace",
            ));
        }
        if days == Some(0) {
            return Err(AppError::invalid("the key would already be expired"));
        }
        let name = grant.name.clone();
        self.change(org, actor, "create API key", &name, |tx, o| {
            check_scope(o, &grant)?;
            let used = tx
                .all::<ApiKey>(KEYS)?
                .iter()
                .filter(|k| k.org == org && k.is_active())
                .count();
            self.room(o, Resource::ApiKeys, used)?;
            let expires = days.map(|d| now().saturating_add(d.saturating_mul(DAY)));
            let (key, token) = new_key(org, grant, expires);
            tx.put(KEYS, &key.id, &key)?;
            Ok(token)
        })
    }

    /// Replaces a key by one with the same rights; the old token stops at once.
    pub fn rotate_key(
        &self,
        org: &str,
        actor: &str,
        by: Role,
        id: &str,
    ) -> Result<String, AppError> {
        self.change(org, actor, "rotate API key", id, |tx, _| {
            let old = tx.key(org, id)?;
            owner_holds_admin_keys(by, &old.grant)?;
            if !old.is_active() {
                return Err(AppError::Conflict("this key has expired: create another"));
            }
            tx.remove(KEYS, id)?;
            let (key, token) = new_key(org, old.grant, old.expires);
            tx.put(KEYS, &key.id, &key)?;
            Ok(token)
        })
    }

    pub fn revoke_key(&self, org: &str, actor: &str, id: &str) -> Result<(), AppError> {
        self.change(org, actor, "revoke API key", id, |tx, _| {
            tx.key(org, id)?;
            tx.remove(KEYS, id)
        })
    }

    /// The key behind a token. Read from the store every time: a revocation
    /// holds from the next request on.
    pub fn authenticate(&self, token: &str) -> Result<ApiKey, AppError> {
        let (id, secret) = token
            .strip_prefix(KEY_PREFIX)
            .and_then(|t| t.split_once('_'))
            .ok_or(AppError::Unauthorized)?;
        self.key(id)?
            .filter(|k| same(&hash(&k.salt, secret), &k.hash) && k.is_active())
            .ok_or(AppError::Unauthorized)
    }

    pub fn key(&self, id: &str) -> Result<Option<ApiKey>, AppError> {
        self.get(KEYS, id)
    }

    pub fn keys(&self, org: &str) -> Result<Vec<ApiKey>, AppError> {
        let mut keys: Vec<ApiKey> = self.all(KEYS)?;
        keys.retain(|k| k.org == org);
        Ok(keys)
    }

    pub fn add_integration(
        &self,
        org: &str,
        actor: &str,
        host: GitHost,
    ) -> Result<Integration, AppError> {
        self.change(org, actor, "add webhook", host.as_str(), |tx, o| {
            let used = tx
                .all::<Integration>(INTEGRATIONS)?
                .iter()
                .filter(|i| i.org == org)
                .count();
            self.room(o, Resource::Integrations, used)?;
            let new = Integration {
                id: random_hex::<8>(),
                org: org.to_owned(),
                host,
            };
            tx.put(INTEGRATIONS, &new.id, &new)?;
            Ok(new)
        })
    }

    pub fn remove_integration(&self, org: &str, actor: &str, id: &str) -> Result<(), AppError> {
        self.change(org, actor, "remove webhook", id, |tx, _| {
            tx.get::<Integration>(INTEGRATIONS, id)?
                .filter(|i| i.org == org)
                .ok_or(AppError::NotFound("webhook"))?;
            tx.remove(INTEGRATIONS, id)
        })
    }

    pub fn integration(&self, id: &str) -> Result<Option<Integration>, AppError> {
        self.get(INTEGRATIONS, id)
    }

    pub fn integrations(&self, org: &str) -> Result<Vec<Integration>, AppError> {
        let mut all: Vec<Integration> = self.all(INTEGRATIONS)?;
        all.retain(|i| i.org == org);
        Ok(all)
    }

    pub fn used(&self, org: &Org) -> Result<Vec<Used>, AppError> {
        let keys = self.keys(&org.slug)?;
        let integrations = self.integrations(&org.slug)?.len();
        Ok(Resource::ALL
            .into_iter()
            .map(|resource| Used {
                resource,
                used: match resource {
                    Resource::Members => org.members.len(),
                    Resource::Repos => org.repos().count(),
                    Resource::Workspaces => org.workspaces.len(),
                    Resource::ApiKeys => keys.iter().filter(|k| k.is_active()).count(),
                    Resource::Integrations => integrations,
                },
                limit: self.edition.limit(org.plan, resource),
            })
            .collect())
    }

    /// Refuses when a downgrade left more than the plan allows.
    pub fn check_within_plan(&self, org: &Org) -> Result<(), AppError> {
        for u in self.used(org)? {
            if let Some(limit) = u.limit.filter(|limit| u.used > *limit) {
                return Err(QuotaError {
                    resource: u.resource,
                    used: u.used,
                    limit,
                    plan: org.plan,
                }
                .into());
            }
        }
        Ok(())
    }

    /// Changes the sync state of a repository; does nothing once it is removed.
    pub fn set_sync(&self, key: &RepoKey, f: impl FnOnce(&mut SyncState)) -> Result<(), AppError> {
        self.update(|tx| {
            let mut org = tx.org(&key.org)?;
            let repo = org
                .workspaces
                .get_mut(&key.workspace)
                .and_then(|w| w.repos.get_mut(&key.repo));
            if let Some(repo) = repo {
                f(&mut repo.sync);
                tx.put_org(&org)?;
            }
            Ok(())
        })
    }

    /// Syncs a stopped server left unfinished.
    pub fn unfinished_syncs(&self) -> Result<Vec<RepoKey>, AppError> {
        let mut out = Vec::new();
        for org in self.orgs()? {
            for (workspace, ws) in &org.workspaces {
                for (repo, r) in &ws.repos {
                    if matches!(r.sync.status, SyncStatus::Queued | SyncStatus::Running) {
                        out.push(RepoKey {
                            org: org.slug.clone(),
                            workspace: workspace.clone(),
                            repo: repo.clone(),
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn audit(
        &self,
        org: &str,
        actor: &str,
        action: &str,
        target: &str,
        outcome: &str,
    ) -> Result<(), AppError> {
        self.update(|tx| tx.audit(org, actor, action, target, outcome))
    }

    /// The latest entries, newest first.
    pub fn audit_log(&self, org: &str, count: usize) -> Result<Vec<Audit>, AppError> {
        let table = self.db.begin_read()?.open_table(AUDIT)?;
        let (from, to) = (format!("{org}\0"), format!("{org}\x01"));
        let mut out = Vec::new();
        for entry in table.range(from.as_str()..to.as_str())?.rev().take(count) {
            out.push(serde_json::from_slice(entry?.1.value())?);
        }
        Ok(out)
    }

    pub fn usage(&self, org: &str) -> Result<Usage, AppError> {
        Ok(self.get(USAGE, org)?.unwrap_or_default())
    }

    pub fn add_usage(&self, counts: &HashMap<String, Usage>) -> Result<(), AppError> {
        self.update(|tx| {
            for (org, more) in counts {
                let mut total: Usage = tx.get(USAGE, org)?.unwrap_or_default();
                total.mcp_calls += more.mcp_calls;
                total.tokens_saved += more.tokens_saved;
                tx.put(USAGE, org, &total)?;
            }
            Ok(())
        })
    }

    /// Applies a payment event once, whatever the number of deliveries.
    pub fn apply_billing(
        &self,
        provider: &str,
        event: &BillingEvent,
    ) -> Result<BillingOutcome, AppError> {
        self.update(|tx| {
            let id = format!("{provider}\0{}", event.id);
            if tx.get::<u64>(BILLING_EVENTS, &id)?.is_some() {
                return Ok(BillingOutcome::Duplicate);
            }
            let mut org = tx.org(&event.org)?;
            tx.put(BILLING_EVENTS, &id, &now())?;
            let replaced = matches!(
                (&org.subscription, &event.subscription),
                (Some(current), Some(other)) if current != other
            );
            let outcome = if event.at < org.billed_at {
                BillingOutcome::Stale
            } else if replaced && !matches!(event.change, BillingChange::Active(_)) {
                BillingOutcome::Superseded
            } else {
                BillingOutcome::Applied
            };
            let what = match event.change {
                BillingChange::Active(plan) => plan.as_str(),
                BillingChange::PaymentFailed => "payment failed",
                BillingChange::Canceled => "canceled",
            };
            if outcome == BillingOutcome::Applied {
                org.billed_at = event.at;
                // shortcut: with two active subscriptions the last event wins, which
                // Polar prevents by default; compare their plans if that changes.
                if event.subscription.is_some() {
                    org.subscription.clone_from(&event.subscription);
                }
                match event.change {
                    BillingChange::Active(plan) => {
                        org.plan = plan;
                        org.suspended = false;
                    }
                    BillingChange::PaymentFailed => org.suspended = true,
                    BillingChange::Canceled => {
                        org.plan = Plan::Free;
                        org.suspended = false;
                    }
                }
                tx.put_org(&org)?;
            }
            let shown = match outcome {
                BillingOutcome::Stale => "ignored, late",
                BillingOutcome::Superseded => "ignored, replaced subscription",
                _ => "ok",
            };
            tx.audit(&org.slug, provider, "billing", what, shown)?;
            Ok(outcome)
        })
    }
}

fn keep_an_owner(org: &Org) -> Result<(), AppError> {
    if org.members.values().any(|r| *r == Role::Owner) {
        return Ok(());
    }
    Err(AppError::Conflict(
        "an organization keeps at least one owner",
    ))
}

/// An admin key is not tied to a member and outlives whoever made it: only
/// owners get to hold its token.
fn owner_holds_admin_keys(by: Role, grant: &Grant) -> Result<(), AppError> {
    if by != Role::Owner && grant.permissions.contains(&Permission::Admin) {
        return Err(AppError::Forbidden(
            "only an owner creates or rotates admin keys",
        ));
    }
    Ok(())
}

/// Refuses a scope naming something the organization does not have.
fn check_scope(org: &Org, grant: &Grant) -> Result<(), AppError> {
    let Some(name) = &grant.workspace else {
        return match grant.repos {
            Some(_) => Err(AppError::invalid(
                "choose the workspace of the repositories the key opens",
            )),
            None => Ok(()),
        };
    };
    let ws = org
        .workspaces
        .get(name)
        .ok_or(AppError::NotFound("workspace"))?;
    let known = |r: &String| ws.repos.contains_key(r);
    if grant.repos.iter().flatten().all(known) {
        Ok(())
    } else {
        Err(AppError::NotFound("repository"))
    }
}

fn new_key(org: &str, grant: Grant, expires: Option<u64>) -> (ApiKey, String) {
    let (id, secret, salt) = (random_hex::<8>(), random_hex::<32>(), random_hex::<16>());
    let token = format!("{KEY_PREFIX}{id}_{secret}");
    let key = ApiKey {
        hash: hash(&salt, &secret),
        id,
        org: org.to_owned(),
        salt,
        grant,
        expires,
    };
    (key, token)
}

fn hash(salt: &str, secret: &str) -> String {
    hex(&sha256(format!("{salt}:{secret}").as_bytes()))
}

fn email(address: &str) -> Result<String, AppError> {
    let address = address.trim().to_lowercase();
    let valid = address.len() <= 254
        && !address.contains(|c: char| c.is_whitespace() || c.is_control())
        && address
            .split_once('@')
            .is_some_and(|(user, host)| !user.is_empty() && host.contains('.'));
    if valid {
        Ok(address)
    } else {
        Err(AppError::invalid("this is not an email address"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(edition: Edition) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("server.redb"), edition).unwrap();
        (dir, store)
    }

    fn org(store: &Store, name: &str, plan: Plan) {
        store.create_org(name, "owner@example.com", plan).unwrap();
        store.add_workspace(name, "t", "main").unwrap();
    }

    fn repo(org: &str, name: &str) -> RepoKey {
        RepoKey {
            org: org.to_owned(),
            workspace: "main".to_owned(),
            repo: name.to_owned(),
        }
    }

    fn read_all() -> Grant {
        Grant {
            name: "ci".to_owned(),
            permissions: [Permission::Read].into(),
            workspace: None,
            repos: None,
        }
    }

    /// Adds until refused; returns how many fitted.
    fn fill(mut add: impl FnMut(usize) -> Result<(), AppError>) -> usize {
        for n in 0.. {
            match add(n) {
                Ok(()) => {}
                Err(AppError::Quota(q)) => {
                    assert_eq!(q.used, q.limit);
                    return n;
                }
                Err(e) => panic!("{e}"),
            }
        }
        unreachable!()
    }

    #[test]
    fn each_plan_stops_at_its_quotas() {
        for (plan, members, others) in [(Plan::Pro, 10, 10), (Plan::Team, 100, 30)] {
            let (_dir, s) = store(Edition::Cloud);
            org(&s, "acme", plan);
            let seats = |n| {
                let who = format!("m{n}@example.com");
                s.set_member("acme", "t", Role::Owner, &who, Role::Readonly)
            };
            assert_eq!(fill(seats) + 1, members);
            assert_eq!(
                fill(|n| s.add_workspace("acme", "t", &format!("w{n}"))) + 1,
                others
            );
            assert_eq!(
                fill(|n| s.add_repo(&repo("acme", &format!("r{n}")), "t", "u", "main")),
                others
            );
            assert_eq!(
                fill(|_| s
                    .create_key("acme", "t", Role::Owner, read_all(), None)
                    .map(drop)),
                others
            );
            assert_eq!(
                fill(|_| s.add_integration("acme", "t", GitHost::Github).map(drop)),
                others
            );
            // Nothing of the refused attempts was kept.
            let found = s.org("acme").unwrap();
            assert_eq!(found.members.len(), members);
            assert_eq!(s.keys("acme").unwrap().len(), others);
            // Rotating is not adding; a revoked key gives its place back.
            let id = s.keys("acme").unwrap()[0].id.clone();
            s.rotate_key("acme", "t", Role::Owner, &id).unwrap();
            let id = s.keys("acme").unwrap()[0].id.clone();
            s.revoke_key("acme", "t", &id).unwrap();
            s.create_key("acme", "t", Role::Owner, read_all(), None)
                .unwrap();
            // A downgrade keeps the data and says what is over.
            s.check_within_plan(&found).unwrap();
            s.set_plan("acme", "t", Plan::Free, false).unwrap();
            let found = s.org("acme").unwrap();
            assert!(matches!(
                s.check_within_plan(&found),
                Err(AppError::Quota(_))
            ));
            assert!(matches!(
                found.check_service(Edition::Cloud),
                Err(AppError::PlanRequired)
            ));
        }
    }

    #[test]
    fn free_holds_one_repository_and_no_key_unless_self_hosted() {
        let (_dir, s) = store(Edition::Cloud);
        org(&s, "solo", Plan::Free);
        s.add_repo(&repo("solo", "a"), "t", "u", "main").unwrap();
        let second = s.add_repo(&repo("solo", "b"), "t", "u", "main");
        assert!(matches!(second, Err(AppError::Quota(q)) if q.limit == 1));
        let key = s.create_key("solo", "t", Role::Owner, read_all(), None);
        assert!(matches!(key, Err(AppError::Quota(q)) if q.limit == 0));

        let (_dir, s) = store(Edition::SelfHostedUnlimited);
        org(&s, "solo", Plan::Free);
        for n in 0..40 {
            let r = repo("solo", &format!("r{n}"));
            s.add_repo(&r, "t", "u", "main").unwrap();
        }
        s.create_key("solo", "t", Role::Owner, read_all(), None)
            .unwrap();
    }

    #[test]
    fn keys_are_hashed_and_stop_when_revoked_rotated_or_expired() {
        let (dir, s) = store(Edition::Cloud);
        org(&s, "acme", Plan::Pro);
        org(&s, "globex", Plan::Pro);
        let token = s
            .create_key("acme", "t", Role::Owner, read_all(), Some(1))
            .unwrap();
        let key = s.authenticate(&token).unwrap();
        assert_eq!(key.org, "acme");
        let secret = token.rsplit('_').next().unwrap();
        assert!(!serde_json::to_string(&key).unwrap().contains(secret));
        assert!(s.authenticate(&format!("{token}0")).is_err());

        // Another organization cannot reach it.
        assert!(s.revoke_key("globex", "t", &key.id).is_err());
        assert!(s.rotate_key("globex", "t", Role::Owner, &key.id).is_err());

        let rotated = s.rotate_key("acme", "t", Role::Owner, &key.id).unwrap();
        assert!(s.authenticate(&token).is_err());
        let key = s.authenticate(&rotated).unwrap();
        let expired = ApiKey {
            expires: Some(now()),
            ..key.clone()
        };
        s.update(|tx| tx.put(KEYS, &key.id, &expired)).unwrap();
        assert!(s.authenticate(&rotated).is_err());
        s.update(|tx| tx.put(KEYS, &key.id, &key)).unwrap();
        s.revoke_key("acme", "t", &key.id).unwrap();
        assert!(s.authenticate(&rotated).is_err());

        drop(s);
        let raw = std::fs::read(dir.path().join("server.redb")).unwrap();
        for token in [&token, &rotated] {
            let secret = token.rsplit('_').next().unwrap().as_bytes();
            assert!(!raw.windows(secret.len()).any(|w| w == secret));
        }
    }

    #[test]
    fn scopes_follow_what_is_removed_and_admin_keys_are_never_scoped() {
        let (_dir, s) = store(Edition::Cloud);
        org(&s, "acme", Plan::Pro);
        let r = repo("acme", "api");
        s.add_repo(&r, "t", "u", "main").unwrap();
        let scoped = Grant {
            workspace: Some("main".to_owned()),
            repos: Some(["api".to_owned()].into()),
            ..read_all()
        };
        let admin = Grant {
            permissions: [Permission::Admin].into(),
            ..scoped.clone()
        };
        assert!(s.create_key("acme", "t", Role::Owner, admin, None).is_err());
        // Admin keys outlive their author: an admin member gets none.
        let unscoped = Grant {
            permissions: [Permission::Admin].into(),
            ..read_all()
        };
        let by_admin = s.create_key("acme", "t", Role::Admin, unscoped.clone(), None);
        assert!(matches!(by_admin, Err(AppError::Forbidden(_))));
        let owned = s.create_key("acme", "t", Role::Owner, unscoped, None);
        let id = s.authenticate(&owned.unwrap()).unwrap().id;
        let rotated = s.rotate_key("acme", "t", Role::Admin, &id);
        assert!(matches!(rotated, Err(AppError::Forbidden(_))));
        let token = s
            .create_key("acme", "t", Role::Owner, scoped, None)
            .unwrap();
        let sees = |repo| s.authenticate(&token).unwrap().sees("main", repo);
        assert!(sees("api") && !sees("web"));
        s.remove_repo(&r, "t").unwrap();
        s.add_repo(&r, "t", "u", "main").unwrap();
        assert!(!sees("api"));
        s.remove_workspace("acme", "t", "main").unwrap();
        assert!(s.authenticate(&token).is_err());
    }

    #[test]
    fn owners_are_protected_and_names_are_checked() {
        let (_dir, s) = store(Edition::Cloud);
        org(&s, "acme", Plan::Pro);
        let owner = "owner@example.com";
        let set = |by, who, role| s.set_member("acme", "t", by, who, role);
        assert!(set(Role::Admin, "x@example.com", Role::Owner).is_err());
        assert!(set(Role::Admin, owner, Role::Readonly).is_err());
        assert!(set(Role::Owner, owner, Role::Readonly).is_err());
        assert!(s.remove_member("acme", "t", Role::Owner, owner).is_err());
        assert!(set(Role::Admin, "not an email", Role::Readonly).is_err());
        for bad in ["", "..", "a/b", "A", "a.b", "-a", "a b", "a\0"] {
            assert!(s.create_org(bad, owner, Plan::Pro).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn billing_events_apply_once_and_in_order() {
        let (_dir, s) = store(Edition::Cloud);
        org(&s, "acme", Plan::Free);
        let from = |subscription: Option<&str>, id: &str, at, change| {
            let event = BillingEvent {
                id: id.to_owned(),
                org: "acme".to_owned(),
                subscription: subscription.map(str::to_owned),
                at,
                change,
            };
            s.apply_billing("mock", &event).unwrap()
        };
        let send = |id: &str, at, change| from(None, id, at, change);
        let state = || {
            let o = s.org("acme").unwrap();
            (o.plan, o.suspended)
        };
        use BillingChange::*;
        assert_eq!(send("1", 10, Active(Plan::Team)), BillingOutcome::Applied);
        assert_eq!(state(), (Plan::Team, false));
        assert_eq!(send("2", 20, PaymentFailed), BillingOutcome::Applied);
        assert_eq!(state(), (Plan::Team, true));
        assert_eq!(send("1", 10, Active(Plan::Team)), BillingOutcome::Duplicate);
        assert_eq!(send("0", 5, Active(Plan::Pro)), BillingOutcome::Stale);
        assert_eq!(state(), (Plan::Team, true));
        assert_eq!(send("3", 30, Canceled), BillingOutcome::Applied);
        assert_eq!(state(), (Plan::Free, false));

        // The end of the old subscription does not close the one that replaced it.
        from(Some("old"), "4", 40, Active(Plan::Pro));
        from(Some("new"), "5", 50, Active(Plan::Team));
        for (id, change) in [("6", PaymentFailed), ("7", Canceled)] {
            let outcome = from(Some("old"), id, 60, change);
            assert_eq!(outcome, BillingOutcome::Superseded);
            assert_eq!(state(), (Plan::Team, false));
        }
        from(Some("new"), "8", 70, Canceled);
        assert_eq!(state(), (Plan::Free, false));

        // Organizations stored before subscriptions were named still open.
        let mut stored = serde_json::to_value(s.org("acme").unwrap()).unwrap();
        stored.as_object_mut().unwrap().remove("subscription");
        assert!(serde_json::from_value::<Org>(stored).is_ok());
    }

    #[test]
    fn the_audit_log_is_bounded_and_private_to_an_organization() {
        let (_dir, s) = store(Edition::Cloud);
        org(&s, "acme", Plan::Pro);
        org(&s, "acme-2", Plan::Pro);
        s.update(|tx| {
            (0..AUDIT_KEPT + 5)
                .try_for_each(|n| tx.audit("acme", "t", "sync", &n.to_string(), "ok"))
        })
        .unwrap();
        let log = s.audit_log("acme", 10_000).unwrap();
        assert_eq!(log.len() as u64, AUDIT_KEPT);
        assert_eq!(log[0].target, (AUDIT_KEPT + 4).to_string());
        assert_eq!(s.audit_log("acme-2", 10_000).unwrap().len(), 2);
    }
}
