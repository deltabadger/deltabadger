//! A12 history repair, shared by the versioned background job and operator CLI.
//! No normal watermark changes or transfer matching.
//! Preview uses SQLite's consistent backup and the production writer on a private database.
use super::{binance_ledger::Packed, binance_writer::{self as writer, Input, Retained}, Key, SyncError};
use crate::{app_config, crypto::Cipher, engine::model::{self, CredentialVersion}, lease};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

/// `account_id`: the account (#710; None for a number 1 that has no row yet).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account { pub user_id:i64, pub exchange_id:i64, pub account_id:Option<i64>, pub key_id:Option<i64> }
/// Include historical scopes even when their original key was deleted or replaced: one per account.
pub fn inventory(c:&Connection)->Result<Vec<Account>,SyncError> {
    let mut s=c.prepare(&format!("SELECT user_id,exchange_id,{} FROM account_transactions UNION SELECT k.user_id,k.exchange_id,{} FROM api_keys k",
                                 crate::venue_ids::row_account("account_transactions"),crate::identity::with_key_account("k",|a|Ok(a.to_string()))?))?;
    let scopes=s.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,Option<i64>>(2)?)))?.collect::<Result<Vec<_>,_>>()?;
    let keys=super::reading_keys_of(c,&[crate::venue::binance::BINANCE,crate::venue::binance::BINANCE_US])?;
    let keys=keys.into_iter().map(|id|super::load_key_of(c,id,&[crate::venue::binance::BINANCE,crate::venue::binance::BINANCE_US])).collect::<Result<Vec<_>,_>>()?;
    let mut out=vec![];
    for (user_id,exchange_id,account_id) in scopes {
        let venue:String=c.query_row("SELECT coalesce(type,'') FROM exchanges WHERE id=?1",[exchange_id],|r|r.get(0))?;
        if [crate::venue::binance::BINANCE,crate::venue::binance::BINANCE_US].contains(&venue.as_str()) {
            out.push(Account{user_id,exchange_id,account_id,key_id:keys.iter().find(|k|k.user_id==user_id && k.exchange_id==exchange_id && k.scope.account==account_id).map(|k|k.id)});
        }
    } Ok(out)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Window {
    pub source:String, pub kind:Option<String>, pub start:i64, pub end:i64,
    pub pages:Vec<String>, pub unresolved:Option<String>,
}
/// `rows`: every event read, each held small (`Packed`) until its bucket's turn.
pub struct Evidence { rows:Vec<Packed>, pub coverage:Vec<Window> }
impl Evidence {
    pub fn new(inputs:Vec<Input>,coverage:Vec<Window>)->Self { Self{rows:inputs.into_iter().map(Packed::guarded).collect(),coverage} }
    pub fn inputs(&self)->Result<Vec<Input>,SyncError> { self.rows.iter().map(Packed::input).collect() }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Batch {
    pub bucket:String, pub before:Option<String>, pub after:String, pub inserted:Vec<Value>,
    pub coverage:Vec<Window>, pub original_checksum:String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Tally { pub fetched:usize, pub missing:usize, pub present:usize, pub suppressed:usize, pub unresolved:usize,
    /// Exact fetched decimal sums by canonical source, coin and entry type.
    pub amounts:BTreeMap<String,BTreeMap<String,String>>,
    pub counts:BTreeMap<String,BTreeMap<String,usize>>,
    #[serde(skip)] seen:std::collections::HashSet<String> }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version:u8, pub user_id:i64, pub exchange_id:i64,
    /// #710 (version 2): the account 2+ the repair writes (None: the exchange's number 1, as every version-1 manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id:Option<i64>,
    pub key_id:i64, pub cutoff:String,
    pub credential:Value, pub evidence:String, pub original:BTreeMap<i64,String>, pub retained:BTreeMap<String,String>,
    pub coverage:Vec<Window>, pub unresolved:Vec<String>, pub tally:Tally, pub batches:Vec<Batch>,
}
impl Manifest { pub fn digest(&self)->String { hash(&serde_json::to_string(self).expect("manifest")) } }
fn hash(text:&str)->String { hex::encode(Sha256::digest(text.as_bytes())) }
fn refuse(reason:&str)->SyncError { SyncError(format!("Binance repair refused: {reason}")) }
/// The manifest version this build writes and applies (#710: 2 names the account; its images carry it).
/// 3: the evidence digest is one of each row's digests.
pub const MANIFEST_VERSION:u8=3;
/// Why a manifest of another version is refused, with nothing written.
pub const OLD_MANIFEST:&str="This repair preview was made by another version. Run a fresh preview.";
fn current(m:&Manifest)->Result<(),SyncError> { if m.version==MANIFEST_VERSION {Ok(())} else {Err(SyncError(OLD_MANIFEST.into()))} }
fn bucket_name(key:&Key,bucket:&str)->String { format!("{}{}",writer::namespace(key),hash(bucket)) }
fn journal(digest:&str,n:usize)->String { format!("rust_binance_a12_v1:repair:{digest}:{n}") }
/// The rows of each collision bucket, by their place in the evidence.
fn groups(e:&Evidence)->Result<BTreeMap<String,Vec<usize>>,SyncError> {
    let mut out=BTreeMap::<String,Vec<usize>>::new();
    for (n,row) in e.rows.iter().enumerate() {out.entry(writer::bucket_id(row.entry())?).or_default().push(n);} Ok(out)
}
fn bucket(e:&Evidence,rows:&[usize])->Result<Vec<Input>,SyncError> { rows.iter().map(|n|e.rows[*n].input()).collect() }
fn evidence_digest(e:&Evidence)->String {
    let mut rows:Vec<_>=e.rows.iter().map(Packed::digest).collect();
    rows.sort();hash(&json!([e.coverage,rows]).to_string())
}
fn metadata(c:&Connection,key:&Key)->Result<BTreeMap<String,String>,SyncError> {
    let prefix=writer::namespace(key);
    let mut s=c.prepare("SELECT key,value FROM app_configs WHERE key LIKE ?1 ORDER BY key")?;
    let rows=s.query_map([format!("{prefix}%")],|r|Ok((r.get::<_,String>(0)?,hash(&r.get::<_,String>(1)?))))?.collect::<Result<_,_>>()?;Ok(rows)
}
fn rows(c:&Connection)->Result<BTreeMap<i64,String>,SyncError> {
    let mut s=c.prepare("SELECT id FROM account_transactions ORDER BY id")?;
    let ids=s.query_map([],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
    ids.into_iter().map(|id|Ok((id,hash(&writer::image(c,id)?.to_string())))).collect()
}
pub fn require_ownership(c:&Connection,cipher:&Cipher)->Result<(),SyncError> {
    if !lease::read(c,cipher).map_err(|_|refuse("unreadable ownership"))?.is_some_and(|v|v["engine"]=="rust") {return Err(refuse("Rust ownership required"))} Ok(())
}
fn require_scope(c:&Connection,key:&Key)->Result<(),SyncError> {
    let current=super::load_key_of(c,key.id,&VENUES)?;
    if (current.user_id,current.exchange_id,current.scope.member)!=(key.user_id,key.exchange_id,key.scope.member) {return Err(refuse("credential scope changed"))} Ok(())
}
fn integrity(c:&Connection)->Result<(),SyncError> {
    if c.query_row("PRAGMA quick_check",[],|r|r.get::<_,String>(0))?!="ok" || c.prepare("PRAGMA foreign_key_check")?.exists([])? {return Err(refuse("database integrity check failed"))} Ok(())
}
/// What every slice and session reads of one evidence, worked out once.
struct Prepared { evidence:Arc<Evidence>, digest:String, groups:BTreeMap<String,Vec<usize>>,
    /// The identities read in two buckets: they settle neither.
    split:std::collections::HashSet<[u8;32]> }
fn identity(i:&Input)->Option<[u8;32]> { i.event.key().map(|k|Sha256::digest(k.tuple().as_bytes()).into()) }
impl Prepared {
    fn of(evidence:Arc<Evidence>)->Result<Self,SyncError> {
        let groups=groups(&evidence)?;
        let mut first=std::collections::HashMap::<[u8;32],&str>::new();let mut split=std::collections::HashSet::new();
        for (name,rows) in &groups {for k in bucket(&evidence,rows)?.iter().filter_map(identity) {if *first.entry(k).or_insert(name)!=name.as_str() {split.insert(k);}}}
        drop(first);
        Ok(Self{digest:evidence_digest(&evidence),groups,split,evidence})
    }
}
/// Where the slice before ended: its last bucket, its windows as it left them, and the ledger and buckets it verified.
struct After { bucket:String, coverage:Vec<Window>, rows:BTreeMap<i64,String>, retained:BTreeMap<String,String> }
/// Dropped with the run that started a preview: the preview ends at its next bucket.
struct Cancel(Arc<std::sync::atomic::AtomicBool>);
impl Drop for Cancel { fn drop(&mut self) {self.0.store(true,std::sync::atomic::Ordering::Relaxed);} }
/// Where an event is read: its endpoint, its record's type and its time.
struct Place { path:&'static str, kind:Option<String>, at:i64 }
fn place(i:&Input)->Option<Place> {
    use super::binance_ledger as b;
    let tuple:Value=serde_json::from_str(i.event.key()?.tuple()).expect("canonical tuple");
    let path=match tuple[1].as_str().unwrap_or("") {"deposit"=>b::DEPOSITS_PATH,"withdrawal"=>b::WITHDRAWALS_PATH,"dust-in"|"dust-out"=>b::DUST_PATH,
        prefix=>b::EARN.iter().find(|e|e.2==prefix).map_or("",|e|e.0)};
    Some(Place{path,kind:i.entry.raw.value["type"].as_str().map(str::to_string),at:writer::identity_ms(i.entry.transacted_at?)})
}
fn covers(w:&Window,places:&[Place])->bool {
    places.iter().any(|p|w.source==p.path && w.kind.as_deref().is_none_or(|kind|p.kind.as_deref()==Some(kind)) && p.at>=w.start && p.at<=w.end)
}
fn unresolved_windows(m:&mut Manifest,places:&[Place],reason:&str) {
    for w in &mut m.coverage {if w.unresolved.is_none() && covers(w,places) {w.unresolved=Some(reason.into());}}
}
/// No source writes, including a marker, checkpoint, timestamp or cache change.
pub fn dry_run(c:&Connection,cipher:&Cipher,key:&Key,version:&CredentialVersion,cutoff:DateTime<Utc>,e:&Arc<Evidence>)->Result<Manifest,SyncError> {
    Ok(preview(&private_copy(c)?,cipher,key,version,cutoff,&Prepared::of(e.clone())?,None,usize::MAX,&Default::default())?.0)
}
/// The whole install as it is now, in memory: what a preview writes to.
fn private_copy(c:&Connection)->Result<Connection,SyncError> {
    let mut copy=Connection::open_in_memory()?;
    // One step: the copy holds one read snapshot, so concurrent engine and web writes (WAL) never restart it.
    match rusqlite::backup::Backup::new(c,&mut copy)?.step(-1)? {
        rusqlite::backup::StepResult::Done=>{}
        _=>return Err(refuse("ledger busy; retry")),
    }
    // Foreign keys and the membership triggers checked on the copy as on the install.
    crate::store::configure(&copy)?;Ok(copy)
}
/// Changed buckets one preview of the job holds: each keeps its after-images until written, some 10 KB.
const SLICE:usize=2000;
/// How long one unit of buckets may hold the jobs' database.
const UNIT:std::time::Duration=std::time::Duration::from_millis(50);
/// `after`: the slice before; what it verified must still stand, or the run starts over. Ends once `most` buckets change:
/// the manifest covers the buckets it reached, and the last of them is returned when others are left.
#[allow(clippy::too_many_arguments)]
fn preview(copy:&Connection,cipher:&Cipher,key:&Key,version:&CredentialVersion,cutoff:DateTime<Utc>,p:&Prepared,after:Option<&After>,most:usize,cancel:&std::sync::atomic::AtomicBool)->Result<(Manifest,Option<String>),SyncError> {
    let e=p.evidence.as_ref();
    require_ownership(copy,cipher)?;integrity(copy)?;
    if !model::credential_is_current(copy,version)? {return Err(refuse("credentials changed"))}
    require_scope(copy,key)?;
    let mut m=Manifest{version:MANIFEST_VERSION,user_id:key.user_id,exchange_id:key.exchange_id,account_id:key.scope.member,key_id:key.id,cutoff:cutoff.to_rfc3339(),credential:version.cache_stamp(),
        evidence:p.digest.clone(),original:rows(copy)?,retained:metadata(copy,key)?,coverage:after.map_or_else(||e.coverage.clone(),|a|a.coverage.clone()),unresolved:vec![],tally:Tally::default(),batches:vec![]};
    let mut old=m.original.clone();
    let original_checksum=hash(&json!(m.original).to_string());
    // Rows and buckets written since the slice before are this slice's to judge; what that slice verified may not have moved.
    if after.is_some_and(|a|a.rows.iter().any(|(id,h)|m.original.get(id)!=Some(h)) || a.retained.iter().any(|(k,h)|m.retained.get(k)!=Some(h))) {return Err(refuse("ledger rows or links changed; repeat dry run"))}
    // Nothing else writes the private copy: its retained history is read once.
    let mut retained=Retained::default();
    let mut last:Option<String>=None;
    for (bucket_id,rows) in &p.groups {
        if after.is_some_and(|a|*bucket_id<=a.bucket) {continue}
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {return Err(refuse("run ended"))}
        if m.batches.len()>=most {settled(&m)?;return Ok((m,last))}
        last=Some(bucket_id.clone());
        let input=bucket(e,rows)?;let places:Vec<_>=input.iter().filter_map(place).collect();
        let name=bucket_name(key,bucket_id);let before=app_config::get_plain(copy,&name).map_err(SyncError)?;
        let incomplete=e.coverage.iter().any(|w|w.unresolved.is_some() && covers(w,&places));
        if incomplete || input.iter().filter_map(identity).any(|k|p.split.contains(&k)) {
            m.unresolved.push(format!("{}: {}",hash(bucket_id),if incomplete {"source coverage is incomplete"}else{"canonical identity appears in multiple buckets"}));tally(&mut m.tally,&input,&old,None)?;unresolved_windows(&mut m,&places,"unresolved collision bucket");continue;
        }
        let tx=model::immediate(copy)?;
        let fenced=model::fence_versions(&tx,std::slice::from_ref(version))?;
        let _guard=AppendOnly::new(copy);
        let (out,added)=match writer::store_with(&fenced,cipher,key,&input,&mut retained,cutoff) {
            Ok(out)=>out,
            Err(error) if error.0.starts_with("Binance A12 unresolved:")=> {
                m.unresolved.push(format!("{}: {}",hash(bucket_id),error.0));tally(&mut m.tally,&input,&old,None)?;unresolved_windows(&mut m,&places,"unresolved collision bucket");continue;
            }, Err(error)=>return Err(error),
        };
        let after=app_config::get_plain(&fenced,&name).map_err(SyncError)?;
        tally(&mut m.tally,&input,&old,after.as_deref())?;
        if out.skipped>0 {unresolved_windows(&mut m,&places,"intentionally suppressed; unrecovered");}
        if after!=before {
            let inserted=new_rows(&fenced,old.last_key_value().map_or(0,|(id,_)|*id))?;
            for row in &inserted {old.insert(row["id"].as_i64().expect("row id"),hash(&row.to_string()));}
            m.batches.push(Batch{bucket:bucket_id.clone(),before,after:after.ok_or_else(||refuse("missing writer journal"))?,inserted,
                // The pages' hashes stay with the manifest's own windows: a copy for every bucket was most of a journal.
                coverage:m.coverage.iter().filter(|w|covers(w,&places)).map(|w|Window{pages:vec![],..w.clone()}).collect(),
                original_checksum:original_checksum.clone()});
        }
        tx.commit()?;retained.add(added);
    }
    settled(&m)?;Ok((m,None))
}
/// Every event fetched is counted once, in number and in amount.
fn settled(m:&Manifest)->Result<(),SyncError> {
    if m.tally.fetched!=m.tally.missing+m.tally.present+m.tally.suppressed+m.tally.unresolved {return Err(refuse("coverage equality failed"))}
    for sums in m.tally.amounts.values() {
        let value=|category:&str|crate::v2::BigDec::parse(sums.get(category).map_or("0",String::as_str)).map_err(|_|refuse("invalid sum"));
        let mut parts=crate::v2::BigDec::zero();
        for category in ["missing","present","suppressed","unresolved"] {parts=&parts+&value(category)?;}
        if parts!=value("fetched")? {return Err(refuse("decimal coverage equality failed"))}
    }
    Ok(())
}
// Count canonical identities, not repeated page observations, and partition exact source amounts.
fn tally(t:&mut Tally,input:&[Input],old:&BTreeMap<i64,String>,after:Option<&str>)->Result<(),SyncError> {
    let metadata:Value=after.map(serde_json::from_str).transpose().map_err(|_|refuse("unreadable writer decision"))?.unwrap_or(Value::Null);
    for i in input {
        let event=serde_json::to_value(&i.event).expect("event");
        if !t.seen.insert(event["key"].to_string()) {continue}
        let binding=metadata["bindings"].as_array().and_then(|b|b.iter().find(|b|b["event"]["key"]==event["key"]));
        // D-BINANCE-DUST-CSV-TWIN: an event a stored file pair already is, is present.
        let file_twin=metadata["file_twins"].as_array().is_some_and(|t|t.iter().any(|t|t["event"]["key"]==event["key"]));
        let category=match binding {
            None if file_twin=>{t.present+=1;"present"},
            None=>{t.unresolved+=1;"unresolved"},Some(b) if b["suppressed"]==true=>{t.suppressed+=1;"suppressed"},
            Some(b) if b["row_id"].as_i64().is_some_and(|id|old.contains_key(&id))=>{t.present+=1;"present"},Some(_)=>{t.missing+=1;"missing"},
        };t.fetched+=1;
        let scope=json!([event["source"],i.entry.base_currency,i.entry.entry_type]).to_string();
        let counts=t.counts.entry(scope.clone()).or_default();for category in ["fetched",category] {*counts.entry(category.into()).or_default()+=1;}
        let sums=t.amounts.entry(scope).or_default();
        for category in ["fetched",category] {let old=sums.entry(category.into()).or_insert_with(||"0.0".into());
            *old=(&crate::v2::BigDec::parse(old).map_err(|_|refuse("invalid sum"))?+&i.entry.base_amount).to_s_f();}
    } Ok(())
}
/// Validate even a zero-batch approval. Nothing is written on a no-op or stale approval.
pub fn validate(c:&Connection,cipher:&Cipher,key:&Key,m:&Manifest,approved:&str,e:&Evidence)->Result<(),SyncError> {
    current(m)?;
    if m.digest()!=approved || evidence_digest(e)!=m.evidence || (key.id,key.user_id,key.exchange_id,key.scope.member)!=(m.key_id,m.user_id,m.exchange_id,m.account_id) {return Err(refuse("approval, scope or fetched evidence changed"))}
    let version=CredentialVersion::from_stamp(&m.credential).ok_or_else(||refuse("unreadable credential fence"))?;
    let tx=model::immediate(c)?;let fenced=model::fence_versions(&tx,&[version])?;require_ownership(&fenced,cipher)?;
    require_scope(&fenced,key)?;
    if m.batches.is_empty() && (rows(&fenced)?!=m.original || metadata(&fenced,key)?!=m.retained) {return Err(refuse("ledger changed"))} Ok(())
}
/// Only the new rows are read after a bucket. The preview maintains its original map incrementally.
fn new_rows(c:&Connection,after:i64)->Result<Vec<Value>,SyncError> {
    let mut s=c.prepare("SELECT id FROM account_transactions WHERE id>?1 ORDER BY id")?;
    let ids=s.query_map([after],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
    ids.into_iter().map(|id|writer::image(c,id).map_err(SyncError::from)).collect()
}

/// SQLite enforces preservation during each writer unit, including statements issued by triggers.
/// The writer only appends ledger rows. It never edits existing rows, links or API-key watermarks.
/// Refusing triggered inserts also prevents REPLACE's implicit deletes from bypassing this guard.
struct AppendOnly<'a>(&'a Connection);
impl<'a> AppendOnly<'a> {
    fn new(c:&'a Connection)->Self {
        use rusqlite::hooks::{AuthAction,AuthContext,Authorization};
        c.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Update{table_name:"account_transactions"|"api_keys"|"transactions"|"exchange_account_rows"|"exchange_account_transactions",..}
            | AuthAction::Delete{table_name:"account_transactions"|"api_keys"|"transactions"|"exchange_account_rows"|"exchange_account_transactions"} => Authorization::Deny,
            AuthAction::Insert{..}|AuthAction::Update{..}|AuthAction::Delete{..} if ctx.accessor.is_some()=>Authorization::Deny,
            _=>Authorization::Allow,
        }));Self(c)
    }
}
impl Drop for AppendOnly<'_> {
    fn drop(&mut self){self.0.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>)->rusqlite::hooks::Authorization>);}
}

/// An approval's verified state. Whole-ledger checks happen once, on any intervening database change,
/// and at final verification. SQLite's connection change counter and data_version cover local and
/// other-connection writes; the address binds the cache to the connection that was actually checked.
/// Never persisted: after a crash the first batch validates the durable checkpoints again.
pub struct ApplySession {
    approved:String, manifest:Arc<Manifest>, prepared:Arc<Prepared>, history:Retained,
    stamp:Option<(usize,u64,i64)>, expected:BTreeMap<i64,String>, retained:BTreeMap<String,String>,
    committed:std::collections::BTreeSet<usize>, checks:usize,
}
impl ApplySession {
    pub fn new(manifest:Arc<Manifest>,approved:&str,evidence:Arc<Evidence>)->Result<Self,SyncError> {
        current(&manifest)?;
        Self::with(manifest,approved,Arc::new(Prepared::of(evidence)?))
    }
    fn with(manifest:Arc<Manifest>,approved:&str,prepared:Arc<Prepared>)->Result<Self,SyncError> {
        let m=manifest.as_ref();
        current(m)?;
        if m.digest()!=approved || prepared.digest!=m.evidence {return Err(refuse("approval or fetched evidence changed"))}
        Ok(Self{approved:approved.into(),history:Retained::default(),manifest,prepared,stamp:None,
            expected:BTreeMap::new(),retained:BTreeMap::new(),committed:Default::default(),checks:0})
    }
    #[doc(hidden)]
    pub fn full_checks(&self)->usize {self.checks}
    fn stamp(c:&Connection)->Result<(usize,u64,i64),SyncError> {
        Ok((c as *const Connection as usize,c.total_changes(),c.query_row("PRAGMA data_version",[],|r|r.get(0))?))
    }
    fn check(&mut self,c:&Connection,key:&Key,m:&Manifest)->Result<(),SyncError> {
        self.checks+=1;
        let mut expected=m.original.clone();let mut retained=m.retained.clone();let mut committed=std::collections::BTreeSet::new();
        for (i,b) in m.batches.iter().enumerate() {
            if let Some(saved)=app_config::get_plain(c,&journal(&self.approved,i)).map_err(SyncError)? {
                if saved!=serde_json::to_string(b).expect("batch") || app_config::get_plain(c,&bucket_name(key,&b.bucket)).map_err(SyncError)?.as_deref()!=Some(&b.after) {return Err(refuse("committed batch changed"))}
                committed.insert(i);retained.insert(bucket_name(key,&b.bucket),hash(&b.after));
                for row in &b.inserted {expected.insert(row["id"].as_i64().ok_or_else(||refuse("invalid after-image"))?,hash(&row.to_string()));}
            }
        }
        if rows(c)?!=expected || metadata(c,key)?!=retained {return Err(refuse("ledger rows or links changed; repeat dry run"))}
        integrity(c)?;
        self.expected=expected;self.retained=retained;self.committed=committed;Ok(())
    }
    fn scope(&self,key:&Key,m:&Manifest)->Result<(),SyncError> {
        if (key.id,key.user_id,key.exchange_id,key.scope.member)!=(m.key_id,m.user_id,m.exchange_id,m.account_id) {return Err(refuse("approval scope changed"))} Ok(())
    }
    /// One bounded, atomic collision bucket. A stale database always requires fresh validation.
    pub fn apply_batch(&mut self,c:&Connection,cipher:&Cipher,key:&Key,n:usize)->Result<usize,SyncError> {
        // The session owns its approved manifest and inputs; neither can change between units.
        let manifest=self.manifest.clone();let m=manifest.as_ref();
        self.scope(key,m)?;
        let cutoff=m.cutoff.parse::<DateTime<Utc>>().map_err(|_|refuse("invalid cutoff"))?;
        let batch=m.batches.get(n).ok_or_else(||refuse("unknown batch"))?;
        let version=CredentialVersion::from_stamp(&m.credential).ok_or_else(||refuse("unreadable credential fence"))?;
        let tx=model::immediate(c)?;let fenced=model::fence_versions(&tx,&[version])?;require_ownership(&fenced,cipher)?;
        require_scope(&fenced,key)?;
        let stamp=Self::stamp(c)?;
        if self.stamp!=Some(stamp) {self.check(&fenced,key,m)?;self.history=Retained::default();}
        if self.committed.range(..n).count()!=n {return Err(refuse("resume batches in manifest order"))}
        if self.committed.contains(&n) {self.stamp=Some(stamp);return Ok(0)}
        // A failed unit must not leave a reusable validation cache.
        self.stamp=None;
        let name=bucket_name(key,&batch.bucket);
        if app_config::get_plain(&fenced,&name).map_err(SyncError)?!=batch.before {return Err(refuse("bucket or suppression changed; repeat dry run"))}
        let input=bucket(&self.prepared.evidence,self.prepared.groups.get(&batch.bucket).ok_or_else(||refuse("missing bucket evidence"))?)?;
        let _guard=AppendOnly::new(c);
        let (out,added)=writer::store_with(&fenced,cipher,key,&input,&mut self.history,cutoff)?;
        if app_config::get_plain(&fenced,&name).map_err(SyncError)?.as_deref()!=Some(&batch.after) {return Err(refuse("writer decision changed; repeat dry run"))}
        let inserted=new_rows(&fenced,self.expected.last_key_value().map_or(0,|(id,_)|*id))?;
        if inserted!=batch.inserted || out.imported!=batch.inserted.len() {return Err(refuse("inserted after-image or count changed"))}
        writer::mark(&fenced,cutoff)?;
        app_config::set_plain(&fenced,&journal(&self.approved,n),&serde_json::to_string(batch).expect("batch"),cutoff).map_err(SyncError)?;
        tx.commit()?;
        self.history.add(added);
        for row in &inserted {self.expected.insert(row["id"].as_i64().expect("row id"),hash(&row.to_string()));}
        self.retained.insert(name,hash(&batch.after));self.committed.insert(n);
        // Keep the data_version read under the transaction, never one read after another writer could commit.
        self.stamp=Some((stamp.0,c.total_changes(),stamp.2));Ok(out.imported)
    }
    pub fn verify(&mut self,c:&Connection,cipher:&Cipher,key:&Key)->Result<(),SyncError> {
        self.finish(c,cipher,key,|_|Ok(()))
    }
    fn finish(&mut self,c:&Connection,cipher:&Cipher,key:&Key,done:impl FnOnce(&model::FencedTransaction<'_>)->Result<(),SyncError>)->Result<(),SyncError> {
        let manifest=self.manifest.clone();let m=manifest.as_ref();
        self.scope(key,m)?;
        let tx=model::immediate(c)?;
        let version=CredentialVersion::from_stamp(&m.credential).ok_or_else(||refuse("unreadable credential fence"))?;
        let fenced=model::fence_versions(&tx,&[version])?;require_ownership(&fenced,cipher)?;
        require_scope(&fenced,key)?;
        self.check(&fenced,key,m)?;
        if self.committed.len()!=m.batches.len() {return Err(refuse("uncommitted batches"))}
        let _guard=AppendOnly::new(c);
        done(&fenced)?;tx.commit()?;Ok(())
    }
}

/// Standalone CLI-compatible unit; callers applying several batches reuse ApplySession.
#[allow(clippy::too_many_arguments)]
pub fn apply_batch(c:&Connection,cipher:&Cipher,key:&Key,m:&Manifest,approved:&str,e:&Arc<Evidence>,n:usize)->Result<usize,SyncError> {
    ApplySession::new(Arc::new(m.clone()),approved,e.clone())?.apply_batch(c,cipher,key,n)
}

/// Re-fetch every reachable affected source, independent of normal sync watermarks.
/// No margin/futures or negative-control endpoint is requested. Failures are fixed diagnostics,
/// never venue response bodies (which can echo credentials).
pub async fn fetch<T:crate::venue::http::Transport,K:crate::engine::Clock+?Sized>(venue:&crate::venue::binance::BinanceVenue<T>,clock:&K,cutoff:DateTime<Utc>,us:bool,pacing:super::binance_ledger::Pacing)->Evidence {
    use super::binance_ledger as b;
    // Every entry fetched so far (its digest), kept as windows arrive rather than rebuilt for each one.
    let mut prior=std::collections::HashSet::<[u8;32]>::new();
    let mut e=Evidence{rows:vec![],coverage:vec![Window{source:"margin/futures".into(),kind:None,start:b::HISTORY_FROM_MS,end:cutoff.timestamp_millis(),pages:vec![],unresolved:Some("excluded under Q2/Q11; losses unresolved".into())}]};
    let mut sources=vec![(b::DEPOSITS_PATH,None,b::HISTORY_FROM_MS,89),(b::WITHDRAWALS_PATH,None,b::HISTORY_FROM_MS,89)];
    if !us {
        sources.push((b::DUST_PATH,None,b::DUST_FROM_MS,89));
        for (path,_,_,_) in b::EARN {for kind in if path==b::EARN[0].0 {vec![Some("BONUS"),Some("REALTIME"),Some("REWARDS")]}else{vec![None]} {sources.push((path,kind,b::EARN_FROM_MS,30));}}
    }
    for (path,kind,floor,days) in sources {
        if floor>b::HISTORY_FROM_MS {e.coverage.push(Window{source:path.into(),kind:kind.map(str::to_string),start:b::HISTORY_FROM_MS,end:floor.min(cutoff.timestamp_millis()),pages:vec![],unresolved:Some("history predates endpoint retention".into())});}
        let capital=[b::DEPOSITS_PATH,b::WITHDRAWALS_PATH].contains(&path);let dust=path==b::DUST_PATH;let size=if capital {b::PAGE}else{100};
        for (start,end) in b::windows(floor,cutoff.timestamp_millis(),days) {
            let mut w=Window{source:path.into(),kind:kind.map(str::to_string),start,end,pages:vec![],unresolved:None};
            let mut window_inputs=vec![];let mut seen=std::collections::HashSet::new();let mut expected_total=None;
            for page in 0..=b::MAX_ENTRIES/size {
                let delay=if path==b::WITHDRAWALS_PATH {pacing.withdrawals}else if !capital && !dust {pacing.earn}else{std::time::Duration::ZERO};
                tokio::time::sleep(delay).await;
                let mut q=vec![("startTime",start.to_string()),("endTime",end.to_string()),("recvWindow",crate::venue::binance::READ_RECV_WINDOW.to_string())];
                if capital {q.extend([("offset",(page*size).to_string()),("limit",size.to_string())]);}
                else if !dust {q.extend([("current",(page+1).to_string()),("size",size.to_string())]);}
                if let Some(kind)=kind {q.push(("type",kind.into()));}
                let body=match venue.history_get(path,q,clock.now(),b::MAX_PAGE_BYTES).await {
                    Ok(body)=>body,
                    // Only an absent/gone endpoint establishes an unavailable window. Authentication,
                    // bad-request, throttling and transport errors must not complete the repair version.
                    Err(status) if !matches!(status,Some(404|410))=>{
                        w.unresolved=Some("retryable venue read".into());e.coverage.push(w);return e;
                    },
                    Err(_)=>{w.unresolved=Some("venue window unavailable".into());break},
                };
                w.pages.push(hash(&body));
                let decoded=(|| {
                    let node=b::page_of(&body,"repair page",b::MAX_PAGE_NODES).map_err(|_|"malformed page")?;
                    if capital {return b::objects(&node,"transfers").map_err(|_|"missing transfers array")}
                    let raw=super::activities::Raw::from_node(&node).map_err(|_|"missing page object")?;
                    if !dust {
                        let total=raw.value["total"].as_u64().or_else(||raw.value["total"].as_str().and_then(|s|s.parse().ok())).ok_or("missing total")? as usize;
                        if total>b::MAX_ENTRIES || expected_total.is_some_and(|old|old!=total) {return Err("changing or excessive total")}
                        expected_total=Some(total);
                    }
                    b::objects(raw.member(if dust {"userAssetDribblets"}else{"rows"}).ok_or("missing history array")?,"history").map_err(|_|"malformed history array")
                })();
                let rows=match decoded {Ok(rows)=>rows,Err(why)=>{w.unresolved=Some(why.into());break}};
                if (dust && rows.len()>=100) || rows.len()>size || expected_total.is_some_and(|n|page*size+rows.len()>n) || (!rows.is_empty() && !seen.insert(hash(&body))) {w.unresolved=Some("truncated or repeated page".into());break}
                for raw in &rows {
                    if dust && !raw.value["userAssetDribbletDetails"].is_array() {w.unresolved=Some("missing dust details".into());break}
                    match b::repair_map(path,kind,raw) {
                    Ok(inputs) if inputs.iter().all(|i|i.entry.transacted_at.is_some_and(|t|{let at=writer::identity_ms(t);at>=start && at<=end}))=>window_inputs.extend(inputs.into_iter().map(Packed::guarded)),
                    _=>{w.unresolved=Some("unresolved identity, pending transfer or out-of-window record".into());break}
                }}
                if w.unresolved.is_some(){break}
                if window_inputs.len()+e.rows.len()>b::MAX_ENTRIES {w.unresolved=Some("history exceeds run bound".into());break}
                if !capital && !dust && rows.len()<size && (page*size+rows.len())!=expected_total.unwrap_or(0) {w.unresolved=Some("incomplete page total".into());break}
                if dust || rows.len()<size || expected_total.is_some_and(|n|(page+1)*size>=n) {break}
                if page==b::MAX_ENTRIES/size {w.unresolved=Some("page budget exhausted".into());}
            }
            if w.unresolved.is_none() {
                // Inclusive abutting windows can repeat their boundary record. Preserve multiplicity
                // within an answer: two indistinguishable rewards must still be unresolved.
                let fresh:Vec<_>=window_inputs.into_iter().map(|row|(row.entry_digest(),row)).filter(|(d,_)|!prior.contains(d)).collect();
                prior.extend(fresh.iter().map(|(d,_)|*d));
                e.rows.extend(fresh.into_iter().map(|(_,row)|row));
            }
            e.coverage.push(w);
        }
    } e
}

/// Increment for a new repair algorithm. Completion is install-wide and scoped by this version;
/// it does not certify that Binance supplied every historical window.
/// 2: D-BINANCE-DUST-CSV-TWIN settles exact file dust twins, so a finished version 1 reads its history again.
pub const REPAIR_VERSION:i64=2;
pub const JOB:&str="binance_history_repair";
const ACCOUNT_JOB:&str="binance_history_repair_account";
const VENUES:[&str;2]=[crate::venue::binance::BINANCE,crate::venue::binance::BINANCE_US];

/// The live reader uses precisely the sync job's credentials, proxy, hosts and pacing.
#[allow(async_fn_in_trait)]
pub trait HistoryReader {
    async fn read(&self,key:&Key,credentials:&crate::crypto::Credentials,proxy:Option<&str>,clock:&dyn crate::engine::Clock,cutoff:DateTime<Utc>)->Evidence;
    /// The same read owning all it needs, to run beside the runner, tried again as `retry` says while the venue fails
    /// (None: it kept failing). By default there is none, and the job reads inline.
    fn beside(&self,_:&Key,_:&crate::crypto::Credentials,_:Option<&str>,_:DateTime<Utc>,_:crate::jobs::Retry)->Option<Download> {None}
}
pub type Download=std::pin::Pin<Box<dyn std::future::Future<Output=Option<Evidence>>+Send>>;
/// The venue failed in a way another read may not.
fn retryable(e:&Evidence)->bool {e.coverage.iter().any(|w|w.unresolved.as_deref()==Some("retryable venue read"))}
impl<C:super::jobs::Connect> HistoryReader for C {
    async fn read(&self,key:&Key,credentials:&crate::crypto::Credentials,proxy:Option<&str>,clock:&dyn crate::engine::Clock,cutoff:DateTime<Utc>)->Evidence {
        let venue=crate::venue::binance::BinanceVenue::new(self.binance_transport(credentials,proxy),
            &self.binance_base(&key.exchange_type).unwrap_or_default(),&credentials.secret).background();
        fetch(&venue,clock,cutoff,key.exchange_type==VENUES[1],self.binance_pacing()).await
    }
    fn beside(&self,key:&Key,credentials:&crate::crypto::Credentials,proxy:Option<&str>,cutoff:DateTime<Utc>,retry:crate::jobs::Retry)->Option<Download> {
        let (transport,base)=(self.binance_transport(credentials,proxy),self.binance_base(&key.exchange_type).unwrap_or_default());
        let (secret,us,pacing)=(credentials.secret.clone(),key.exchange_type==VENUES[1],self.binance_pacing());
        Some(Box::pin(async move {
            for failed in 1.. {
                let venue=crate::venue::binance::BinanceVenue::new(transport.clone(),&base,&secret).background();
                let evidence=fetch(&venue,&crate::engine::SystemClock,cutoff,us,pacing).await;
                if !retryable(&evidence) {return Some(evidence)}
                tokio::time::sleep(retry.wait(failed)?).await;
            }
            None
        }))
    }
}

/// A download beside the runner, or what it brought, until it is stored: its key, in the account, under the credential and
/// as the reader it began with.
/// `done`: its result (None: the venue kept failing). Dropped (another credential, the scheduler stopped), it is aborted.
struct Reading { key:i64, account:(i64,i64,Option<i64>), version:CredentialVersion, entry:Option<super::Reader>, task:tokio::task::JoinHandle<()>, done:Arc<std::sync::Mutex<Option<Option<Arc<Evidence>>>>> }
impl Reading { fn result(&self)->Option<Option<Arc<Evidence>>> {self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()} }
impl Drop for Reading { fn drop(&mut self) {self.task.abort();} }
const RETRY:crate::jobs::Retry=crate::jobs::Retry::Polynomial{attempts:5};

/// The download can take over an hour on an IP many installs share. In the scheduler's job (`beside`) it runs beside the
/// runner, as a wide import's does: the run that begins it returns at once, and the run it wakes stores it.
pub struct HistoryRepair<R> { pub reader:R, version:i64, beside:bool, retry:crate::jobs::Retry, reading:std::cell::RefCell<Option<Reading>> }
impl<R> HistoryRepair<R> {
    pub fn new(reader:R)->Self {Self{reader,version:REPAIR_VERSION,beside:false,retry:RETRY,reading:Default::default()}}
    /// The scheduler's job: it downloads beside the runner.
    pub fn beside(self)->Self {Self{beside:true,..self}}
    /// How a download beside the runner is tried again (tests).
    #[doc(hidden)]
    pub fn retrying(self,retry:crate::jobs::Retry)->Self {Self{retry,..self}}
    /// Whether a download has ended and is still in hand (tests).
    #[doc(hidden)]
    pub fn downloaded(&self)->bool {self.reading.borrow().as_ref().is_some_and(|r|r.result().is_some())}
    #[doc(hidden)]
    pub fn with_version(self,version:i64)->Self {Self{version,..self}}
}
impl<R:HistoryReader> crate::jobs::Job for HistoryRepair<R> {
    fn spec(&self)->crate::jobs::Spec {
        use crate::jobs::{schedule::{Schedule,Jitter},Spec};
        Spec{name:JOB,scope:Some(self.version.to_string()),schedule:Some(Schedule::Daily{hour:3,minute:0}),
            jitter:Jitter::NONE,retry:RETRY,deadline:super::jobs::LEDGER_DEADLINE}
    }
    fn run<'a>(&'a self,cx:crate::jobs::Cx<'a>,_:Vec<crate::jobs::Wake>)->crate::jobs::JobFuture<'a> {
        Box::pin(async move {match self.run_history(&cx).await {
            Ok(out)=>out,
            Err(_)=>crate::jobs::Outcome::Transient("Binance history repair incomplete; retry scheduled".into()),
        }})
    }
}
fn account_scope(version:i64,key:&Key)->String {
    match key.scope.member {None=>format!("{version}:{}:{}",key.user_id,key.exchange_id),Some(n)=>format!("{version}:{}:{}@{n}",key.user_id,key.exchange_id)}
}
pub fn gap_key(owner:i64)->String {format!("rust_binance_repair_gaps.{owner}")}

/// What a run has of one key's history.
enum Read { Ready(Arc<Evidence>), Begun, Failed }
impl<R:HistoryReader> HistoryRepair<R> {
    /// The key's history: read here, or beside the runner, where one download is begun, waited for and then kept until
    /// `run_history` has stored it (a run that fails or is cut off leaves it to the next).
    async fn evidence(&self,cx:&crate::jobs::Cx<'_>,key:&Key,credentials:&crate::crypto::Credentials,version:&CredentialVersion,cutoff:DateTime<Utc>)->Result<Read,String> {
        let (id,account)=(key.id,(key.user_id,key.exchange_id,key.scope.member));
        let held=self.reading.borrow_mut().take();
        if let Some(r)=held.filter(|r|r.key==id && r.account==account && r.version.cache_stamp()==version.cache_stamp()) {
            let (version,entry)=(r.version.clone(),r.entry);
            if cx.db.run(move |c,_|super::jobs::still_reads(c,id,&version,entry)).await? {
                // (A download that ended with nothing, its key having moved for a moment, is begun again.)
                let (ended,result)=(r.task.is_finished(),r.result());
                let out=match result {Some(Some(e))=>Some(Read::Ready(e)),Some(None)=>return Ok(Read::Failed),None if !ended=>Some(Read::Begun),None=>None};
                if let Some(out)=out {*self.reading.borrow_mut()=Some(r);return Ok(out)}
            }
        }
        let (_,proxy)=super::jobs::venue_of(&cx.db,key.id).await.map_err(|e|e.0)?;
        let download=if self.beside {self.reader.beside(key,credentials,proxy.as_deref(),cutoff,self.retry)} else {None};
        let Some(download)=download else {
            let evidence=self.reader.read(key,credentials,proxy.as_deref(),cx.clock,cutoff).await;
            return if retryable(&evidence) {Err("retryable venue read".into())} else {Ok(Read::Ready(Arc::new(evidence)))}
        };
        let entry=cx.db.run(move |c,_|super::reader_entry(c,id).map_err(|e|e.0)).await?;
        let done=Arc::new(std::sync::Mutex::new(None));
        let (slot,wakers,db,scope,held)=(done.clone(),cx.wakers.clone(),cx.db.clone(),self.version.to_string(),version.clone());
        let task=tokio::spawn(async move {
            // A key deleted, rotated or handed off ends the download, with nothing in hand.
            let moved=async {loop {
                tokio::time::sleep(super::jobs::READ_WATCH).await;
                let held=held.clone();
                if let Ok(false)=db.run(move |c,_|super::jobs::still_reads(c,id,&held,entry)).await {break}
            }};
            let read=tokio::time::timeout(super::jobs::BINANCE_READ_CAP,download);
            tokio::select! {
                read=read=>*slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)=Some(read.ok().flatten().map(Arc::new)),
                ()=moved=>{}
            }
            wakers.wake(JOB,Some(&scope),None);
        });
        *self.reading.borrow_mut()=Some(Reading{key:id,account,version:version.clone(),entry,task,done});
        Ok(Read::Begun)
    }
    async fn run_history(&self,cx:&crate::jobs::Cx<'_>)->Result<crate::jobs::Outcome,String> {
        use crate::jobs::{state,Outcome};
        let (revision,now)=(self.version,cx.clock.now());
        let start=cx.db.run(move |c,cipher| {
            if require_ownership(c,cipher).is_err(){return Ok(None)}
            let scope=revision.to_string();let mut state=state::read(c,JOB,Some(&scope))?;
            if state.last_success_at.is_some(){return Ok(None)}
            let keys=super::reading_keys_of(c,&VENUES).map_err(|e|e.0)?;
            if keys.is_empty(){return Ok(None)}
            let cutoff=state.source_at.unwrap_or(now);
            state.source_at=Some(cutoff);state.importing_revision=Some(revision);state.incomplete_since.get_or_insert(now);
            state::write(c,JOB,Some(&scope),&state,now)?;
            Ok(Some((cutoff,keys)))
        }).await?;
        let Some((cutoff,keys))=start else{self.reading.borrow_mut().take();return Ok(Outcome::NothingNew)};
        // What was read for a key that is read no more is not kept.
        self.reading.borrow_mut().take_if(|r|!keys.contains(&r.key));
        // A wide import being read beside the runner is stored first (it reads the same history, so little is left to
        // write here), and wakes this job when it ends.
        if cx.wakers.repair_waits() {return Ok(Outcome::NothingNew)}
        let mut completed=vec![];let mut unresolved=0;
        for id in keys {
            let captured=cx.db.run(move |c,cipher| {
                let tx=c.unchecked_transaction().map_err(|e|e.to_string())?;
                require_ownership(&tx,cipher).map_err(|e|e.0)?;
                let key=super::load_key_of(&tx,id,&VENUES).map_err(|e|e.0)?;
                let (credentials,version)=super::credentials_with_version(&tx,cipher,id).map_err(|e|e.0)?;
                let saved=app_config::get_plain(&tx,&state::key(ACCOUNT_JOB,Some(&account_scope(revision,&key))))?
                    .and_then(|s|serde_json::from_str::<Value>(&s).ok());
                let done=saved.as_ref().is_some_and(|v|v["credential"]==version.cache_stamp() && v["last_success_at"].is_string());
                let gaps=saved.as_ref().and_then(|v|v["unresolved"].as_u64()).unwrap_or(0) as usize;
                Ok((key,credentials,version,done,gaps))
            }).await?;
            let (key,credentials,version,done,gaps)=captured;
            completed.push((key.clone(),version.clone()));
            if done {unresolved+=gaps;continue}
            let evidence=match self.evidence(cx,&key,&credentials,&version,cutoff).await? {
                Read::Ready(evidence)=>evidence, Read::Begun=>return Ok(Outcome::NothingNew),
                Read::Failed=>return Ok(Outcome::Failed("Binance history repair incomplete; the next scheduled run reads again".into())),
            };
            // A slice at a time: previewed on a private copy, written, and only then the next.
            let prepared=Arc::new(tokio::task::spawn_blocking(move ||Prepared::of(evidence)).await.map_err(|e|e.to_string())?.map_err(|e|e.0)?);
            let mut after:Option<After>=None;let (mut open,mut inserted)=(0,0);
            let (session,gaps)=loop {
                // Only taking the copy holds the jobs' database; the preview works off it.
                let (copy,cipher)=cx.db.run(|c,cipher|Ok((private_copy(c).map_err(|e|e.0)?,cipher.clone()))).await?;
                let (key_copy,version_copy,prepared)=(key.clone(),version.clone(),prepared.clone());
                let cancel=Cancel(Default::default());let ended=cancel.0.clone();
                let (manifest,mut session,left)=tokio::task::spawn_blocking(move || -> Result<_,String> {
                    let (m,left)=preview(&copy,&cipher,&key_copy,&version_copy,cutoff,&prepared,after.as_ref(),SLICE,&ended).map_err(|e|e.0)?;
                    let m=Arc::new(m);
                    let session=ApplySession::with(m.clone(),&m.digest(),prepared).map_err(|e|e.0)?;
                    Ok((m,session,left))
                }).await.map_err(|e|e.to_string())??;
                drop(cancel);
                if !manifest.batches.is_empty() {
                    // The pages the journals' windows were read from, kept once for the slice.
                    let (name,pages)=(format!("rust_binance_a12_v1:repair:{}:windows",manifest.digest()),serde_json::to_string(&manifest.coverage).expect("windows"));
                    cx.db.run(move |c,_|app_config::set_plain(c,&name,&pages,now)).await?;
                }
                let mut n=0;
                while n<manifest.batches.len() {
                    let (key,batches)=(key.clone(),manifest.batches.len());
                    // Whole buckets, each its own transaction, for one write unit's time.
                    let (next,to,count)=cx.db.run(move |c,cipher| {
                        let (began,mut to,mut count)=(std::time::Instant::now(),n,0);
                        while to<batches && (to==n || began.elapsed()<UNIT) {count+=session.apply_batch(c,cipher,&key,to).map_err(|e|e.0)?;to+=1;}
                        Ok((session,to,count))
                    }).await?;
                    (session,n)=(next,to);inserted+=count;
                    // Normal sync's write gap gives other engine and web writers a turn between units.
                    tokio::time::sleep(super::WRITE_GAP).await;
                }
                open+=manifest.unresolved.len();
                let Some(bucket)=left else {break (session,open+manifest.coverage.iter().filter(|w|w.unresolved.is_some()).count())};
                let key_copy=key.clone();
                let (rows,retained)=cx.db.run(move |c,cipher| {session.verify(c,cipher,&key_copy).map_err(|e|e.0)?;Ok((session.expected,session.retained))}).await?;
                after=Some(After{bucket,coverage:manifest.coverage.clone(),rows,retained});
            };
            let mut session=session;
            unresolved+=gaps;
            let owner=key.user_id;
            cx.db.run(move |c,cipher| {
                session.finish(c,cipher,&key,|fenced| {
                    // A diagnostic no page reads (D-GAP-EVIDENCE-ONLY): its windows are open for every account and no import closes
                    // them; what they cost shows through the tracker's balance checks.
                    let name=gap_key(key.user_id);
                    let mut stored:Value=app_config::get_plain(fenced,&name).map_err(SyncError)?
                        .and_then(|s|serde_json::from_str(&s).ok()).filter(Value::is_object).unwrap_or_else(||json!({}));
                    stored[key.exchange_id.to_string()]=json!({"credential":version.cache_stamp(),"unresolved":gaps,"version":revision});
                    app_config::set_plain(fenced,&name,&stored.to_string(),now).map_err(SyncError)?;
                    let scope=account_scope(revision,&key);
                    app_config::set_plain(fenced,&state::key(ACCOUNT_JOB,Some(&scope)),
                        &json!({"last_success_at":now.to_rfc3339(),"revision":revision,"credential":version.cache_stamp(),"unresolved":gaps}).to_string(),now).map_err(SyncError)?;
                    Ok(())
                }).map_err(|e|e.0)
            }).await?;
            self.reading.borrow_mut().take();
            crate::engine::log(&format!("[binance-history-repair] version {revision}: an account is stored, {inserted} rows inserted"));
            // D-SYNC-DONE-TOAST: the walk woken here ends the import's toast (LedgerWalk).
            cx.wakers.wake(crate::tracker::jobs::TRACKER_LEDGER,Some(&owner.to_string()),None);
        }
        cx.db.run(move |c,cipher| {
            let tx=model::immediate(c).map_err(|e|SyncError::from(e).0)?;
            let versions:Vec<_>=completed.iter().map(|(_,v)|v.clone()).collect();
            let fenced=model::fence_versions(&tx,&versions).map_err(|e|SyncError::from(e).0)?;
            require_ownership(&fenced,cipher).map_err(|e|e.0)?;
            for (key,_) in &completed {require_scope(&fenced,key).map_err(|e|e.0)?;}
            // A key added while the requests were in flight must be included before install completion.
            let mut current=super::reading_keys_of(&fenced,&VENUES).map_err(|e|e.0)?;
            let mut expected:Vec<_>=completed.iter().map(|(key,_)|key.id).collect();current.sort();expected.sort();
            if current!=expected {return Err("reading keys changed".into())}
            let scope=revision.to_string();let mut state=state::read(&fenced,JOB,Some(&scope))?;
            state.revision=Some(revision);state.importing_revision=None;state.incomplete_since=None;
            state.last_success_at=Some(now);state.last_run_at=Some(now);
            let _guard=AppendOnly::new(c);
            state::write(&fenced,JOB,Some(&scope),&state,now)?;tx.commit().map_err(|e|e.to_string())
        }).await?;
        crate::engine::log(&format!("[binance-history-repair] version {revision}: complete, {unresolved} unresolved buckets/windows"));
        Ok(Outcome::Done)
    }
}
