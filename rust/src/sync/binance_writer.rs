//! A12 identity writer shared by live Binance sync and file import.
//! Network work and input assembly happen outside the transaction.
//! The caller supplies complete collision buckets; errors must roll back the enclosing transaction.
use super::{activities::Entry, binance_identity::{classify, Candidate, Decision, Event}, ledger::{self, Outcome}, Key, SyncError};
use crate::{app_config, crypto::Cipher, engine::model::FencedTransaction, v2::BigDec};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Undo only 2.x's sub-millisecond floating-point timestamp rounding. Canonical
/// source evidence keeps integer milliseconds; ledger timestamps remain unchanged.
pub(crate) fn identity_ms(at: DateTime<Utc>) -> i64 { (at.timestamp_micros()+500).div_euclid(1000) }
pub const MARKER: &str = "rust_binance_a12_v1:install_written";
const PREFIX: &str = "rust_binance_a12_v1:bucket:";
const LIMIT: usize = 1000;
#[derive(Clone)]
pub struct Input { pub entry: Entry, pub event: Event }
#[derive(Serialize, Deserialize)]
struct Binding { event: Event, row_id: i64, raw: Value, at: i64, kind: i64, coin: String, amount: String,
    net: String, tx_id: String, group: Option<String>, inserted: bool, suppressed: bool, suppression_reason: Option<String>, after: Value }
#[derive(Serialize, Deserialize)]
struct Bucket { version: u8, legacy: String, bindings: Vec<Binding>,
    /// D-BINANCE-DUST-CSV-TWIN: the events a whole id-less file dust pair already is (its group), never written as rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] file_twins: Vec<FileTwin> }
#[derive(Clone, Serialize, Deserialize)]
struct FileTwin { event: Event, group: String,
    /// #1110: the API's time of the conversion (ms); a twin kept before carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")] at: Option<i64> }
mod dust;
fn refused(reason: &str) -> SyncError { SyncError(format!("Binance A12 unresolved: {reason}")) }
/// Only named import identity refusals are validation failures. Ownership, SQL and
/// unexpected errors remain errors even if they mention A12.
pub(crate) fn csv_refusal(error: &SyncError) -> Option<&str> {
    let reason = error.0.strip_prefix("Binance A12 unresolved: ")?;
    matches!(reason,
        "unreadable identity metadata" | "conflicting bucket digest" | "unsupported bucket" |
        "missing retained identity" | "duplicate or conflicting retained digest" |
        "suppression has no retained reason" | "unreadable retained identity evidence" |
        "partial CSV dust pair" | "exported identity has no retained binding" | "exported CSV identity changed" |
        "ambiguous CSV identity" | "partial suppressed pair" | "CSV identities are not one-to-one" |
        "CSV alias points to deleted row" | "CSV alias changed" | "missing CSV candidate raw data" |
        "unreadable CSV candidate raw data" | "CSV candidate identity changed" | "CSV candidate is not one whole pair" |
        "CSV cannot exclude a suppressed event" | "missing CSV outgoing leg" | "missing CSV incoming leg" |
        "ambiguous CSV dust pair" | "partial existing CSV dust pair" | "ambiguous CSV dust identity" |
        "CSV dust identity has no proven whole-pair match" | "CSV group is already occupied"
    ).then_some(reason)
}
fn hash(s: &str) -> String { hex::encode(Sha256::digest(s.as_bytes())) }
/// The bucket names of `key`'s account: number 1's as before, an account 2+'s with `@{account}` (outside number 1's
/// range scan and its repair's `LIKE` prefix). The writer's and the A12 repair's one spelling.
pub(super) fn namespace(key: &Key) -> String {
    match key.scope.member { None => format!("{PREFIX}{}:{}:",key.user_id,key.exchange_id), Some(n) => format!("{PREFIX}{}:{}@{n}:",key.user_id,key.exchange_id) }
}
/// SQL: the key's account's rows of `account_transactions` (#710).
fn mine(key: &Key) -> String { key.scope.rows("account_transactions") }
/// `mine`, asked of each row another index found: `mine` itself lists the whole of an account 2+.
fn mine_of_row(key: &Key) -> String { format!("{} IS {}",key.scope.member_sql("account_transactions"),key.scope.member.map_or("NULL".into(),|n|n.to_string())) }
pub(super) fn bucket_id(e: &Entry) -> Result<String,SyncError> {
    let id=e.tx_id.as_deref().filter(|s|!s.trim().is_empty()).ok_or_else(||refused("missing legacy bucket"))?;
    Ok(if id.starts_with("dust-") { id.strip_suffix("-in").or_else(||id.strip_suffix("-out")).unwrap_or(id) }else{id}.into())
}
/// Preserve complete legacy collision buckets across bounded write transactions.
/// `input`: the guarded entries with their places in the read; each batch is named by those places.
pub(crate) fn batches<'a>(input: impl Iterator<Item = (usize, &'a Entry)>) -> Result<BTreeMap<usize, Vec<usize>>, SyncError> {
    let mut groups: BTreeMap<String, (usize, usize, Vec<usize>)> = BTreeMap::new();
    for (n, e) in input {let group=groups.entry(bucket_id(e)?).or_insert_with(|| (n,n,vec![]));group.1=n;group.2.push(n);}
    if groups.values().any(|(_, _, g)| g.len() > LIMIT) { return Err(refused("collision bucket exceeds bound")); }
    let mut groups:Vec<_>=groups.into_values().collect();groups.sort_by_key(|(first,_,_)|*first);
    let mut batches:BTreeMap<usize,Vec<usize>>=BTreeMap::new();let mut end=None;
    for (first,last,mut group) in groups {
        if batches.last_key_value().is_some_and(|(_,b)|end==Some(first) && b.len()+group.len()<=100) {
            batches.last_entry().unwrap().get_mut().append(&mut group);
        }else{batches.insert(first,group);}
        end=Some(last+1);
    }
    Ok(batches)
}

pub fn written(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS(SELECT 1 FROM app_configs WHERE key=?1)",[MARKER],|r|r.get(0))
}
fn ownership(c: &FencedTransaction<'_>, cipher: &Cipher, key: &Key) -> Result<(),SyncError> {
    if ![crate::venue::binance::BINANCE,crate::venue::binance::BINANCE_US].contains(&key.exchange_type.as_str()) {return Err(refused("wrong venue"))}
    if c.is_autocommit() || !crate::lease::read(c,cipher).map_err(|_|refused("unreadable ownership"))?.is_some_and(|v|v["engine"]=="rust") {
        return Err(refused("Rust ownership required"));
    } Ok(())
}
pub(super) fn mark(c: &FencedTransaction<'_>, now: DateTime<Utc>) -> Result<(),SyncError> {
    if !written(c)? {app_config::set_plain(c,MARKER,"1",now).map_err(SyncError)?;} Ok(())
}
/// A file's rows rewrite the account's history: the published walk and what the page showed of it go too.
fn invalidate(c: &Connection, owner: i64) -> Result<(),SyncError> { crate::tracker::invalidate_user(c,owner)?; Ok(()) }
/// A row as the writer and the repair compare it: its columns, `tx_id` its venue id wherever its account keeps it, and
/// for an account 2+'s row `account_id` its account (#710).
pub(super) fn image(c: &Connection, id: i64) -> Result<Value,rusqlite::Error> {
    // An account 2+'s row only: a number-1 row reads exactly as 2.x's (its recorded after-images).
    let (venue,member)=if crate::venue_ids::ready(c)? {(crate::venue_ids::row_id("account_transactions"),
        "(SELECT m.account_id FROM exchange_account_rows m WHERE m.account_transaction_id = account_transactions.id)".to_string())} else {("tx_id".into(),"NULL".into())};
    let mut s=c.prepare(&format!("SELECT *, {venue} AS venue_id_710, {member} AS account_id_710 FROM account_transactions WHERE id=?1"))?;
    let names=s.column_names().iter().map(|n|n.to_string()).collect::<Vec<_>>();
    s.query_row([id],|r| {let mut out=serde_json::Map::new();for (i,n) in names.iter().enumerate() {
        let v=match r.get_ref(i)? {rusqlite::types::ValueRef::Null=>Value::Null,rusqlite::types::ValueRef::Integer(n)=>json!(n),
            rusqlite::types::ValueRef::Real(n)=>json!(n),rusqlite::types::ValueRef::Text(s)=>json!(String::from_utf8_lossy(s)),rusqlite::types::ValueRef::Blob(b)=>json!(hex::encode(b))};out.insert(n.clone(),v);
    }
    if let Some(venue)=out.remove("venue_id_710") {out.insert("tx_id".into(),venue);}
    if let Some(member)=out.remove("account_id_710").filter(|m|!m.is_null()) {out.insert("account_id".into(),member);}
    Ok(Value::Object(out))})
}
/// Whether image `row` is a row of `key`'s account.
fn owned(row: &Value, key: &Key) -> bool {
    row["user_id"]==key.user_id && row["exchange_id"]==key.exchange_id && row["account_id"]==json!(key.scope.member)
}
fn load(c: &Connection, name: &str, legacy: &str) -> Result<Bucket,SyncError> {
    let text:Option<Option<String>>=c.query_row("SELECT value FROM app_configs WHERE key=?1",[name],|r|r.get(0)).optional()?;
    let b:Bucket=match text {None=>Bucket{version:1,legacy:legacy.into(),bindings:vec![],file_twins:vec![]},Some(Some(text))=>serde_json::from_str(&text).map_err(|_|refused("unreadable bucket"))?,Some(None)=>return Err(refused("empty bucket"))};
    if b.legacy!=legacy {return Err(refused("conflicting bucket digest"))} validate(&b)?;Ok(b)
}
fn validate(b: &Bucket) -> Result<(),SyncError> {
    if b.version!=1 || b.bindings.len()+b.file_twins.len()>LIMIT {return Err(refused("unsupported bucket"))}
    let mut keys=HashSet::new();
    for a in &b.bindings {let k=a.event.key().ok_or_else(||refused("missing retained identity"))?;
        if !keys.insert(k.digest()) {return Err(refused("duplicate or conflicting retained digest"))}
        if a.suppressed && a.suppression_reason.as_deref().is_none_or(str::is_empty) {return Err(refused("suppression has no retained reason"))}
        if !a.event.legacy(&a.raw,a.at).is_ok_and(|e|e.equivalent(&a.event)) {return Err(refused("unreadable retained identity evidence"))}}
    Ok(())
}
/// Every retained bucket of `key`'s account, in key order, each decoded, checked and handed to `f` in turn, then dropped
/// (#1118: what is held is what `f` keeps). Every row is read before a bucket's refusal is returned, so a later SQL
/// error still wins over it, and the first refusal in key order wins among refusals.
fn for_each_bucket(c: &Connection, key: &Key, mut f: impl FnMut(Bucket)) -> Result<(),SyncError> {
    let mut stmt=c.prepare("SELECT key,value FROM app_configs WHERE key>=?1 AND key<?2 ORDER BY key")?;
    let prefix=namespace(key);let mut rows=stmt.query(params![prefix,format!("{prefix}\u{7f}")])?;
    let mut pending=None;
    while let Some(r)=rows.next()? {
        let (name,text)=(r.get::<_,String>(0)?,r.get::<_,String>(1)?);
        if pending.is_some() {continue}
        let read=|| -> Result<Bucket,SyncError> {let b:Bucket=serde_json::from_str(&text).map_err(|_|refused("unreadable identity metadata"))?;
            if name!=format!("{prefix}{}",hash(&b.legacy)) {return Err(refused("conflicting bucket digest"))}validate(&b)?;Ok(b)};
        match read() {Ok(b)=>f(b),Err(e)=>pending=Some(e)}
    }
    pending.map_or(Ok(()),Err)
}

/// What `store` reads of the account's whole retained history: the bucket each retained identity is in, the pair each file
/// group is claimed by, and the ledger's id-less rows. A caller with many calls keeps it between them (read again for each
/// bucket, a long history's cost was its square); it stands only while nothing but those calls wrote (`check`), and what a
/// call adds joins it once written (`Added`).
#[derive(Default)]
pub struct Retained { wanted: Option<HashSet<String>>, read: bool, at: HashMap<[u8;32],[u8;32]>, claims: HashMap<String,String>, refusal: Option<&'static str>, idless: Vec<Idless>,
    stamp: Option<(usize,u64,i64)> }
/// What one `store` wrote that a kept `Retained` must know.
#[derive(Default)]
pub struct Added { at: Vec<([u8;32],[u8;32])>, claims: Vec<(String,Option<String>)> }
/// An id-less ledger row as the twin checks read it. `at`: unreadable, its text. `raw_id`: its raw record's id, None for an
/// unreadable record.
struct Idless { id: i64, kind: i64, coin: String, at: Result<DateTime<Utc>,String>, raw_id: Option<Value>, accepted: bool }
fn sha(text: &str) -> [u8;32] { Sha256::digest(text.as_bytes()).into() }
/// An identity retained in two buckets: in another bucket than any input's.
const SPLIT: [u8;32] = [0;32];
/// The connection, its changes and the other connections' commits, read inside a transaction: equal, nothing wrote between.
fn stamp(c: &Connection) -> rusqlite::Result<(usize,u64,i64)> {
    Ok((c as *const Connection as usize,c.total_changes(),c.query_row("PRAGMA data_version",[],|r|r.get(0))?))
}
thread_local! {
    /// Reads of a whole retained history on this thread (tests).
    #[doc(hidden)]
    pub static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
impl Retained {
    /// For one call storing `input`: only the identities it names are kept (#1118).
    fn of(input: &[Input]) -> Self { Self{wanted:Some(input.iter().filter_map(|i|i.event.key().map(|k|k.digest())).collect()),..Self::default()} }
    /// Read again at the next call if anything else wrote since `settle`. Asked first in the call's transaction.
    pub fn check(&mut self, c: &Connection) -> rusqlite::Result<()> { if self.stamp!=Some(stamp(c)?) {self.read=false;} Ok(()) }
    /// The last word of the call's transaction. A transaction that then fails takes this history with it.
    pub fn settle(&mut self, c: &Connection, added: Added) -> rusqlite::Result<()> { self.add(added);self.stamp=Some(stamp(c)?);Ok(()) }
    /// What a committed call added.
    pub fn add(&mut self, added: Added) {
        for (digest,legacy) in added.at {self.place(digest,legacy);}
        for (group,pair) in added.claims {self.claim(group,pair);}
    }
    fn place(&mut self, digest: [u8;32], legacy: [u8;32]) { self.at.entry(digest).and_modify(|l|if *l!=legacy {*l=SPLIT}).or_insert(legacy); }
    /// D-BINANCE-DUST-CSV-TWIN: one group, one pair. Anything else refuses every call, in the order the claims were read.
    fn claim(&mut self, group: String, pair: Option<String>) {
        let wrong=match pair {None=>Some("unreadable identity metadata"),Some(pair)=>self.claims.insert(group,pair.clone()).is_some_and(|q|q!=pair).then_some("possible nil-ID/CSV twin")};
        self.refusal=self.refusal.or(wrong);
    }
    fn read(&mut self, c: &Connection, key: &Key) -> Result<(),SyncError> {
        if self.read {return Ok(())}
        SCANS.set(SCANS.get()+1);
        let mut new=Self{wanted:self.wanted.take(),stamp:self.stamp,..Self::default()};
        let out=new.fill(c,key);
        if out.is_err() {self.wanted=new.wanted;} else {new.read=true;*self=new;}
        out
    }
    fn fill(&mut self, c: &Connection, key: &Key) -> Result<(),SyncError> {
        for_each_bucket(c,key,|b| {
            let legacy=sha(&b.legacy);
            for k in b.bindings.iter().filter_map(|a|a.event.key()) {if self.wanted.as_ref().is_none_or(|w|w.contains(&k.digest())) {self.place(sha(k.tuple()),legacy);}}
            for t in b.file_twins {self.claim(t.group,t.event.pair_key().map(|p|p.tuple().to_string()));}
        })?;
        let mut s=c.prepare(&format!("SELECT id,entry_type,base_currency,transacted_at,raw_data,{} FROM account_transactions WHERE user_id=?1 AND exchange_id=?2 AND {} AND {} ORDER BY id",
            accepted_sql(c)?,mine(key),key.scope.id_less("account_transactions")))?;
        self.idless=s.query_map(params![key.user_id,key.exchange_id],|r| {
            let (at,raw)=(r.get::<_,String>(3)?,r.get::<_,String>(4)?);
            Ok(Idless{id:r.get(0)?,kind:r.get(1)?,coin:r.get(2)?,at:crate::codec::parse_time(&at).map_err(|_|at),
                raw_id:serde_json::from_str::<Value>(&raw).ok().map(|raw|json!(super::binance_ledger::text(raw.get("id")))),accepted:r.get(5)?})
        })?.collect::<Result<_,_>>()?;
        Ok(())
    }
}
/// #710 7a rule Q3: a row the user imported past the retained-id warning is a plain file row: never a twin.
fn accepted_sql(c: &Connection) -> Result<String,SyncError> {
    Ok(if crate::tracker::import::origins_ready(c)? {format!("EXISTS(SELECT 1 FROM import_row_origins o WHERE o.transaction_id=account_transactions.id AND o.import_kind='{}')",crate::tracker::import::BINANCE_ACCEPTED)}else{"0".into()})
}

/// All rows, aliases, journal after-images, the marker and invalidation share the caller's fence.
/// Existing rows are only read. Suppressions are checked before legacy matching or insertion.
pub fn store(c: &FencedTransaction<'_>, cipher: &Cipher, key: &Key, input: &[Input], now: DateTime<Utc>) -> Result<Outcome,SyncError> {
    Ok(store_with(c,cipher,key,input,&mut Retained::of(input),now)?.0)
}
/// `store` for a caller that keeps what it reads of the retained history between calls.
pub fn store_with(c: &FencedTransaction<'_>, cipher: &Cipher, key: &Key, input: &[Input], retained: &mut Retained, now: DateTime<Utc>) -> Result<(Outcome,Added),SyncError> {
    ownership(c,cipher,key)?;
    retained.read(c,key)?;
    let mut added=Added::default();
    let mut groups:BTreeMap<String,(usize,Vec<&Input>)>=BTreeMap::new();
    for (n,i) in input.iter().enumerate() {if i.event.key().is_none() {return Err(refused("missing stable identity"))}
        let at=i.entry.transacted_at.ok_or_else(||refused("missing time"))?;
        if !i.event.legacy(&i.entry.raw.value,identity_ms(at)).is_ok_and(|e|e.equivalent(&i.event)) {return Err(refused("input context disagrees with raw identity"))}
        let legacy=bucket_id(&i.entry)?;
        if retained.at.get(&sha(i.event.key().unwrap().tuple())).is_some_and(|l|*l!=sha(&legacy)) {
            return Err(refused("canonical identity moved to another legacy bucket"));
        }
        groups.entry(legacy).or_insert_with(||(n,vec![])).1.push(i);}
    // D-BINANCE-DUST-CSV-TWIN: the conversion (pair) each file group already is, across the account; one group, one pair.
    // ponytail: a claim is checked against what is retained and this call, not the whole fetched history: two
    // conversions of one coin's same amount a second apart cannot both happen (the first empties the balance), and the
    // second's bucket is still refused, so nothing wrong is published.
    let mut claims:HashMap<String,String>=HashMap::new();
    if let Some(why)=retained.refusal {return Err(refused(why))}
    let mut out=Outcome::default();
    let mut groups:Vec<_>=groups.into_iter().collect();groups.sort_by_key(|(_, (n,_))|*n);
    for (legacy,(_,mut items)) in groups {
        if items.len()>LIMIT {return Err(refused("collision bucket exceeds bound"))}
        items.sort_by(|a,b| {
            let order=|i:&Input|(i.event.pair_key().unwrap_or_else(||i.event.key().unwrap()).tuple().to_string(),i.entry.entry_type==2);
            order(a).cmp(&order(b))
        });
        let name=format!("{}{}",namespace(key),hash(&legacy));let mut b=load(c,&name,&legacy)?;
        let (bound,twinned)=(b.bindings.len(),b.file_twins.len());
        let before=serde_json::to_string(&b).expect("bucket");
        let mut live=vec![];
        for i in items {if let Some(a)=b.bindings.iter().find(|a|a.event.key()==i.event.key() && a.suppressed) {
            if !a.event.equivalent(&i.event) {return Err(refused("suppressed identity correction"))} out.skipped+=1;
        }else{live.push(i)}}
        if live.is_empty(){continue}
        let mut candidates=vec![];
        for a in b.bindings.iter().filter(|a|!a.suppressed) {
            let row=image(c,a.row_id).map_err(|_|refused("alias points to deleted row"))?;
            if !owned(&row,key) || row["tx_id"]!=a.tx_id {return Err(refused("alias scope changed"))}
            let mut raw:Value=serde_json::from_str(row["raw_data"].as_str().ok_or_else(||refused("missing raw data"))?).map_err(|_|refused("unreadable raw data"))?;
            if let Some(raw)=raw.as_object_mut(){raw.remove("file_twin_at");}
            if !a.event.legacy(&raw,a.at).is_ok_and(|e|e.equivalent(&a.event)) {return Err(refused("retained raw identity changed"))}
            candidates.push(Candidate{row_id:a.row_id,event:Some(a.event.clone()),legacy_id:true});
        }
        // Include every legacy leg and reject possible nil-ID twins before assigning an anchor.
        let ids:HashSet<_>=live.iter().filter_map(|i|i.entry.tx_id.as_deref()).collect();
        // 2.x stored an Earn row it read without its purchase/redeem id under its time: the same event, found there too.
        let timed:Vec<String>=live.iter().filter_map(|i|i.event.legacy_time_id(&i.entry.raw.value)).collect();
        let capital_ids:Vec<_>=live.iter().filter(|i|i.event.capital()).map(|i|json!([i.entry.entry_type,super::binance_ledger::text(i.entry.raw.value.get("id"))])).collect();
        // The rows one of these ids names, each found by the venue-id index; for capital records, the rows whose raw record
        // holds one's id; and the id-less rows. All judged in row order.
        // ponytail: a capital bucket reads every deposit and withdrawal of the account; few beside its trades and rewards.
        let mut named:BTreeMap<i64,(Option<String>,i64,String,String)>=BTreeMap::new();
        let row=|r:&rusqlite::Row<'_>|Ok((r.get::<_,i64>(0)?,(r.get::<_,Option<String>>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)));
        let select=format!("SELECT id,{},entry_type,transacted_at,raw_data FROM account_transactions WHERE user_id=?1 AND exchange_id=?2",key.scope.row_id("account_transactions"));
        {
            // (`+`: an account 2+'s ids are its memberships', not the user's index's.)
            let by_id=if key.scope.member.is_some() {select.replace("user_id=?1 AND exchange_id=?2","+user_id=?1 AND +exchange_id=?2")} else {select.clone()};
            let mut by_id=c.prepare_cached(&format!("{by_id} AND {} AND {}",key.scope.id_is("account_transactions","?3"),mine_of_row(key)))?;
            for name in [legacy.clone(),format!("{legacy}-in"),format!("{legacy}-out")].iter().chain(&timed) {
                for r in by_id.query_map(params![key.user_id,key.exchange_id,name],row)? {let (id,r)=r?;named.insert(id,r);}
            }
        }
        if !capital_ids.is_empty() {
            let mut by_record=c.prepare_cached(&format!("{select} AND {} AND entry_type IN (4,5) AND json_valid(raw_data) AND json_array(entry_type,CAST(json_extract(raw_data,'$.id') AS TEXT)) IN (SELECT value FROM json_each(?3))",mine(key)))?;
            for r in by_record.query_map(params![key.user_id,key.exchange_id,json!(capital_ids).to_string()],row)? {let (id,r)=r?;if r.0.is_some() {named.insert(id,r);}}
        }
        let mut rows:Vec<_>=named.into_iter().map(|(id,r)|(id,Some(r),None)).chain(retained.idless.iter().map(|r|(r.id,None,Some(r)))).collect();
        rows.sort_by_key(|r|r.0);
        let mut file_twins=vec![];
        for (id,named,idless) in rows {
            if candidates.iter().any(|a|a.row_id==id) {continue}
            if let Some(r)=idless {
                if r.accepted {continue}
                let (kind,at)=(r.kind,match &r.at {Ok(at)=>*at,Err(text)=>crate::codec::parse_time(text)?});
                if r.raw_id.as_ref().is_some_and(|id|capital_ids.contains(&json!([kind,id]))) {return Err(refused("nil-ID row retains this capital identity"))}
                if live.iter().any(|i|i.entry.entry_type==kind && i.entry.base_currency.as_deref()==Some(&r.coin) &&
                    (i.entry.transacted_at.is_some_and(|t|(t-at).num_seconds().abs()<=600) || (kind==5 && i.entry.raw.value["completeTime"].as_str()
                        .and_then(|t|chrono::NaiveDateTime::parse_from_str(t,"%Y-%m-%d %H:%M:%S").ok()).is_none_or(|t|(t.and_utc()-at).num_seconds().abs()<=1)))) {
                    // D-BINANCE-DUST-CSV-TWIN: a dust leg is settled below, exactly or refused.
                    if [2,3].contains(&kind) {file_twins.push(id);continue}
                    return Err(refused("possible nil-ID/CSV twin"))
                } continue;
            }
            let Some((txid,kind,at,raw))=named else {continue};
            let (at,decoded)=(crate::codec::parse_time(&at)?,serde_json::from_str::<Value>(&raw).ok());
            let raw=decoded.ok_or_else(||refused("unreadable legacy raw data"))?;
            if !ids.contains(txid.as_deref().unwrap()) && !timed.iter().any(|t|Some(t.as_str())==txid.as_deref()) && !capital_ids.contains(&json!([kind,super::binance_ledger::text(raw.get("id"))])) {continue}
            let mut matches:Vec<Event>=live.iter().filter(|i|i.entry.entry_type==kind).filter_map(|i|i.event.legacy(&raw,identity_ms(at)).ok())
                .filter(|e|e.pair_key().is_none() || live.iter().any(|i|i.event.equivalent(e))).collect();
            matches.dedup_by(|a,b|a.equivalent(b));
            if matches.len()!=1 {return Err(refused("legacy survivor is not uniquely identified"))}
            candidates.push(Candidate{row_id:id,event:matches.pop(),legacy_id:true});
        }
        if !file_twins.is_empty() {
            let present=file_dust_twins(c,key,&file_twins,&live,&candidates)?;
            for (pair,group) in &present {
                // One file pair is one conversion: a group another pair claimed, in any bucket, is the refusal.
                if retained.claims.get(group).is_some_and(|q|q!=pair) || claims.insert(group.clone(),pair.clone()).is_some_and(|q|&q!=pair) {return Err(refused("possible nil-ID/CSV twin"))}
                for i in live.iter().filter(|i|i.event.pair_key().is_some_and(|p|p.tuple()==pair.as_str())) {
                    match b.file_twins.iter().find(|t|t.event.key()==i.event.key()) {
                        Some(t) if &t.group!=group || !t.event.equivalent(&i.event) => return Err(refused("possible nil-ID/CSV twin")),
                        Some(_) => {}, None => b.file_twins.push(FileTwin{event:i.event.clone(),group:group.clone(),at:i.entry.transacted_at.map(|t|t.timestamp_millis())}),
                    }
                }
            }
            let before=live.len();live.retain(|i|!i.event.pair_key().is_some_and(|p|present.contains_key(p.tuple())));out.duplicates+=before-live.len();
        }
        // A retained file twin whose pair no longer settles it is never written over speculatively.
        if live.iter().any(|i|b.file_twins.iter().any(|t|t.event.key()==i.event.key())) {return Err(refused("possible nil-ID/CSV twin"))}
        let events:Vec<_>=live.iter().map(|i|i.event.clone()).collect();let decisions=classify(&events,&candidates);
        if let Some(n)=decisions.iter().position(|d|matches!(d,Decision::Conflict|Decision::Unresolved)) {
            return Err(refused(&format!("conflicting or incomplete collision bucket ({} {}: {} read, {} stored, {bound} retained)",
                events[n].source_name(),if decisions[n]==Decision::Conflict {"conflict"}else{"unresolved"},events.len(),candidates.len())))
        }
        let mut occupied:HashSet<String>=b.bindings.iter().map(|a|a.tx_id.clone()).collect();
        for a in &candidates {occupied.insert(image(c,a.row_id)?["tx_id"].as_str().ok_or_else(||refused("nil anchor"))?.into());}
        for (i,decision) in live.into_iter().zip(decisions) {
            if b.bindings.iter().any(|a|a.event.key()==i.event.key()) {out.duplicates+=1;continue}
            let mut e=i.entry.clone();
            let (id,inserted)=match decision {
                Decision::Existing(id)=>{out.duplicates+=1;(id,false)},
                Decision::Missing=>{
                    if occupied.contains(e.tx_id.as_deref().unwrap()) {e.tx_id=i.event.sibling_id();}
                    if let Some(group)=i.event.group_id(){
                        // (`+`: by the group's index; the planner's own choice reads the user's whole ledger.)
                        let existing:usize=c.query_row(&format!("SELECT count(*) FROM account_transactions WHERE +user_id=?1 AND +exchange_id=?2 AND {} AND group_id=?3",mine_of_row(key)),params![key.user_id,key.exchange_id,group],|r|r.get(0))?;
                        let own=b.bindings.iter().filter(|a|a.event.pair_key()==i.event.pair_key() && !a.suppressed).count();
                        if existing!=own {return Err(refused("canonical group already belongs to other rows"))} e.group_id=Some(group.into());
                    }
                    let id=insert(c,key,&e,now)?;out.imported+=1;occupied.insert(e.tx_id.clone().unwrap());(id,true)
                },_=>unreachable!(),
            };
            let after=image(c,id)?;
            b.bindings.push(Binding {event:i.event.clone(),row_id:id,raw:i.entry.raw.value.clone(),at:identity_ms(i.entry.transacted_at.ok_or_else(||refused("missing time"))?),
                kind:e.entry_type,coin:e.base_currency.as_deref().map(str::to_string).ok_or_else(||refused("missing coin"))?,amount:e.base_amount.to_s_f(),
                net:(&e.base_amount-&e.fee_amount.clone().unwrap_or_else(BigDec::zero)).to_s_f(),tx_id:after["tx_id"].as_str().ok_or_else(||refused("nil anchor"))?.into(),
                group:after["group_id"].as_str().map(str::to_string),inserted,suppressed:false,suppression_reason:None,after});
        }
        if b.bindings.len()+b.file_twins.len()>LIMIT {return Err(refused("retained bucket exceeds bound"))}
        added.at.extend(b.bindings[bound..].iter().filter_map(|a|a.event.key().map(|k|(sha(k.tuple()),sha(&b.legacy)))));
        added.claims.extend(b.file_twins[twinned..].iter().map(|t|(t.group.clone(),t.event.pair_key().map(|p|p.tuple().to_string()))));
        let after=serde_json::to_string(&b).expect("bucket");if after!=before {mark(c,now)?;app_config::set_plain(c,&name,&after,now).map_err(SyncError)?;}
    }
    // Live rows land beside the published walk (its fingerprint moves): the page shows it as updating until the next walk.
    if out.imported>0 {crate::tracker::invalidate_derived(c,key.user_id,now.date_naive())?;} Ok((out,added))
}

/// D-BINANCE-DUST-CSV-TWIN: 2.x kept one detail of a dribblet whose details share a transId, and a Binance file stored the
/// others id-less; the live read returns them all. The file pairs the id-less legs `twins` belong to are those details
/// (their pair keys returned with the file group: present, no row written) only when each pair is whole (one non-BNB
/// out, one BNB in, one time, both id-less and fee-free) and equals exactly one live detail exactly: the out amount, the BNB received less the fee (as
/// the file states it), and a time a second apart at most; no detail is matched twice or already has a stored row.
/// Anything else is the refusal.
fn file_dust_twins(c:&FencedTransaction<'_>, key:&Key, twins:&[i64], live:&[&Input], stored:&[Candidate]) -> Result<BTreeMap<String,String>,SyncError> {
    let twin=||refused("possible nil-ID/CSV twin");
    // Compared as storage keeps them: the REAL the writer would store, never a rounded read-back.
    let stored_as=|d:&BigDec|match ledger::amount_sql(&key.exchange_type,d) {rusqlite::types::Value::Real(f)=>Some(f),rusqlite::types::Value::Text(t)=>t.parse().ok(),rusqlite::types::Value::Integer(n)=>Some(n as f64),_=>None};
    let mut groups=std::collections::BTreeSet::new();
    for id in twins {groups.insert(image(c,*id)?["group_id"].as_str().filter(|g|g.starts_with("dustcsv")).ok_or_else(twin)?.to_string());}
    let mut details:BTreeMap<&str,(Option<&Input>,Option<&Input>)>=BTreeMap::new();
    for i in live {if let Some(p)=i.event.pair_key() {
        let d=details.entry(p.tuple()).or_default();let slot=if i.entry.entry_type==3 {&mut d.0}else{&mut d.1};
        // A detail read twice is classify's to judge, never collapsed here.
        if slot.replace(i).is_some() {return Err(twin())}
    }}
    let mut present=BTreeMap::new();
    let mut stmt=c.prepare(&format!("SELECT id FROM account_transactions WHERE user_id=?1 AND exchange_id=?2 AND {} AND group_id=?3 ORDER BY id",mine(key)))?;
    for group in groups {
        let ids=stmt.query_map(params![key.user_id,key.exchange_id,group],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
        let legs=ids.iter().map(|id|image(c,*id)).collect::<Result<Vec<_>,_>>()?;
        let leg=|kind:i64|legs.iter().find(|r|r["entry_type"]==kind);
        let (Some(out),Some(inn))=(leg(3),leg(2)) else {return Err(twin())};
        let at=crate::codec::parse_time(out["transacted_at"].as_str().ok_or_else(twin)?)?;
        if legs.len()!=2 || legs.iter().any(|r|!r["tx_id"].is_null() || !(r["fee_amount"].is_null() || r["fee_amount"].as_f64()==Some(0.0))) || inn["base_currency"]!="BNB" || out["base_currency"]=="BNB" || out["transacted_at"]!=inn["transacted_at"] {return Err(twin())}
        let amount=|r:&Value|r["base_amount"].as_f64();
        let equals=|(o,i):&(Option<&Input>,Option<&Input>)|->bool {
            let (Some(o),Some(i))=(o,i) else {return false};
            let net=&i.entry.base_amount-&i.entry.fee_amount.clone().unwrap_or_else(BigDec::zero);
            out["base_currency"].as_str()==o.entry.base_currency.as_deref() && i.entry.base_currency.as_deref()==Some("BNB") &&
                amount(out).is_some_and(|a|stored_as(&o.entry.base_amount)==Some(a)) && amount(inn).is_some_and(|a|stored_as(&net)==Some(a)) &&
                [o,i].iter().all(|e|e.entry.transacted_at.is_some_and(|t|(t-at).abs()<=chrono::Duration::seconds(1)))
        };
        let matches:Vec<&str>=details.iter().filter(|(_,d)|equals(d)).map(|(p,_)|*p).collect();
        let [pair]=matches[..] else {return Err(twin())};
        if stored.iter().any(|a|a.event.as_ref().and_then(|e|e.pair_key()).is_some_and(|p|p.tuple()==pair)) || present.insert(pair.to_string(),group.clone()).is_some() {return Err(twin())}
    }
    Ok(present)
}

fn insert(c: &FencedTransaction<'_>, key: &Key, e: &Entry, now: DateTime<Utc>) -> Result<i64,SyncError> { insert_from(c,key,e,None,now) }
/// `insert`, a file's row recorded under importer `origin` (#710 7a rule N8).
fn insert_from(c: &FencedTransaction<'_>, key: &Key, e: &Entry, origin: Option<&str>, now: DateTime<Utc>) -> Result<i64,SyncError> {
    let at=e.transacted_at.ok_or_else(||refused("missing time"))?;
    let coin=e.base_currency.as_deref().filter(|s|!s.is_empty()).ok_or_else(||refused("missing coin"))?;
    let asset=ledger::asset_rule(c,key.exchange_id,&key.exchange_type)?.asset_id(c,Some(coin),&e.raw.value,Some(at))?;
    let amount=|d:&BigDec|ledger::amount_sql(&key.exchange_type,d);
    let fee=e.fee_amount.as_ref().filter(|d|!d.is_zero());
    c.execute("INSERT INTO account_transactions (user_id,api_key_id,exchange_id,entry_type,base_currency,base_amount,quote_currency,quote_amount,fee_currency,fee_amount,tx_id,group_id,description,transacted_at,raw_data,manual_values,base_asset_id,transfer_link_rejected,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,'{}',?16,0,?17,?17)",
        params![key.user_id,key.api_key_id(),key.exchange_id,e.entry_type,coin,amount(&e.base_amount),e.quote_currency,e.quote_amount.as_ref().map(amount),fee.and(e.fee_currency.as_deref()),fee.map(amount),key.scope.stored(e.tx_id.as_deref()),e.group_id,e.description,super::sql_time(at),e.raw.text(),asset,super::sql_time(now)])?;
    let row=c.last_insert_rowid();
    crate::venue_ids::after_insert(c,&key.scope,row,e.tx_id.as_deref())?;
    if let Some(kind)=origin.filter(|_|crate::tracker::import::origins_ready(c).unwrap_or(false)) {crate::tracker::import::record_origin(c,row,kind,now)?;}
    Ok(row)
}

/// The prefix of `store_csv`'s warning (`warned`): its units the user must accept, by first row.
const WARN: &str = "Binance A12 warn: ";
/// The units (`key:first row`) of a file `store_csv` warned about (#710 7a rules P6/Q3), from its error: the spelling
/// `run` gives the units an accepted write stripped, so one digest binds both.
/// D-BINANCE-DUST-WARNS: the suffix of a dust unit the writer warned about or stripped.
pub const DUST_UNIT: &str = ":dust";
pub fn warned(error: &SyncError) -> Option<Vec<String>> {
    Some(error.0.strip_prefix(WARN)?.split(',').map(str::to_string).collect())
}

/// Whole-pair matching also applies to already-stamped anchors. An incoming BNB leg alone
/// never establishes a duplicate; immutable outgoing evidence must identify the same pair.
/// #710 7a rules P6/Q3: a unit whose retained id has no binding here (a single row, or a whole dust pair), matches more
/// than one retained candidate, or names a binding whose amounts the file changed is the file's statement, not a
/// refusal: without `accept` the whole write fails with `warned`'s list of them (nothing kept); with it each is written
/// as plain imported rows, its retained id stripped, recorded as `BINANCE_ACCEPTED`. `origin`: every other inserted
/// row's importer (rule N8). Returns the units it stripped. #710 8a rule R14: a unit is `{unit}:{n}`, `unit` naming the
/// destination (`run` passes `a<account>`, or `n<exchange>` for an account its write makes), so two keyless accounts'
/// units never read alike.
#[allow(clippy::too_many_arguments)]
pub fn store_csv(c: &FencedTransaction<'_>, cipher: &Cipher, key: &Key, entries: &[Entry], unit: &str, origin: &'static str, accept: bool, now: DateTime<Utc>) -> Result<(Outcome,Vec<String>),SyncError> {
    ownership(c,cipher,key)?;
    // #1118: only the retained bindings some file row could reach, a superset of every use below (stream order kept):
    // its id; an id-less row of a compatible kind and its coin, timed in its window (`fits`); or, for a suppressed
    // binding, any row of a compatible kind its coin and time do not rule out (the suppressed-overlap check).
    let class=|kind:i64|if kind==7 {6} else {kind};
    let ids:HashSet<&str>=entries.iter().filter_map(|e|e.tx_id.as_deref()).collect();
    let mut free:HashMap<(i64,&str),Vec<i64>>=HashMap::new();let mut all:HashMap<(i64,&str),Vec<i64>>=HashMap::new();let mut loose=vec![];
    for e in entries {match (e.base_currency.as_deref(),e.transacted_at) {
        (Some(coin),Some(t))=>{let (k,t)=((class(e.entry_type),coin),t.timestamp_millis());all.entry(k).or_default().push(t);
            // #1110: a dust leg reaches the API's pair by coin and time whatever id it carries.
            if e.tx_id.is_none() || dust::is_dust(&[e]) {free.entry(k).or_default().push(t);}
            // A dust credit a file wrote as other income (2.x's lone credit) is the API pair's credit leg's kind.
            if e.entry_type==11 && dust::is_dust(&[e]) {free.entry((2,coin)).or_default().push(t);}}
        (coin,t)=>loose.push((class(e.entry_type),coin,t.map(|t|t.timestamp_millis()))),
    }}
    for times in free.values_mut().chain(all.values_mut()) {times.sort_unstable()}
    let reach=|a:&Binding| -> bool {
        if ids.contains(a.tx_id.as_str()) {return true}
        // `window`'s bounds: Ok(None) when it has none; Err on an overflow `window` itself would not survive, which
        // any row that would evaluate it reaches.
        let span:Result<Option<(i64,i64)>,()>=if a.kind==5 {match a.raw["completeTime"].as_str().and_then(|t|chrono::NaiveDateTime::parse_from_str(t,"%Y-%m-%d %H:%M:%S").ok()) {
                None=>Ok(None),Some(t)=>{let at=t.and_utc().timestamp_millis();at.checked_sub(1000).zip(at.checked_add(1000)).map(Some).ok_or(())}}}
            else if a.kind==4 {a.at.checked_add(600_000).map(|to|Some((a.at,to))).ok_or(())}
            else {a.at.checked_sub(1000).zip(a.at.checked_add(1000)).map(Some).ok_or(())};
        let inside=|t:i64|match span {Ok(Some((from,to)))=>t>=from && t<=to,_=>true};
        let met=|v:&Vec<i64>,windowless:bool|match span {Ok(Some((from,_)))=>v.get(v.partition_point(|t|*t<from)).is_some_and(|t|inside(*t)),Ok(None)=>windowless,Err(())=>true};
        let k=(class(a.kind),a.coin.as_str());
        free.get(&k).is_some_and(|v|met(v,false)) || a.suppressed && (all.get(&k).is_some_and(|v|met(v,true))
            || loose.iter().any(|(kind,coin,t)|*kind==k.0 && coin.is_none_or(|c|c==a.coin) && t.is_none_or(inside)))
    };
    let (mut bindings,mut twins)=(vec![],HashMap::new());
    // #1110: a reached dust leg brings its pair's other leg (one bucket holds both): a dust statement is the whole pair.
    // A file twin's group (a file pair the API adopted) is the API's evidence too.
    for_each_bucket(c,key,|b| {
        let pairs:HashSet<String>=b.bindings.iter().filter(|a|reach(a)).filter_map(|a|a.event.pair_key().map(|p|p.tuple().to_string())).collect();
        bindings.extend(b.bindings.into_iter().filter(|a|reach(a) || a.event.pair_key().is_some_and(|p|pairs.contains(p.tuple()))));
        twins.extend(b.file_twins.into_iter().map(|t|(t.group,t.at)));
    })?;
    let mut units:BTreeMap<crate::sync::activities::Text,(usize,Vec<&Entry>)>=BTreeMap::new();
    for (n,e) in entries.iter().enumerate(){units.entry(e.group_id.clone().unwrap_or_else(||format!("row:{n}").into())).or_insert_with(||(n,vec![])).1.push(e);}
    let mut out=Outcome::default();let mut used=HashSet::new();let mut fallback=vec![];
    let (mut warn,mut stripped)=(vec![],vec![]);
    let mut units:Vec<_>=units.into_values().collect();units.sort_by_key(|(n,_)|*n);
    // #1110: the file's dust conversions, judged whole against the stored ones (binance_writer/dust.rs).
    let max_id:i64=c.query_row("SELECT coalesce(max(id),0) FROM account_transactions",[],|r|r.get(0))?;
    let dust_units:Vec<usize>=(0..units.len()).filter(|&u|dust::is_dust(&units[u].1)).collect();
    let verdicts=dust::judge(c,key,&bindings,&twins,&dust_units.iter().map(|&u|units[u].1.clone()).collect::<Vec<_>>())?;
    let mut verdict_of:HashMap<usize,dust::Verdict>=dust_units.iter().map(|&u|units[u].0).zip(verdicts).collect();
    let mut fresh=vec![];
    for (first,rows) in &units {
        if let Some(verdict)=verdict_of.remove(first) {
            match verdict {
                dust::Verdict::Duplicate(ids)=>{used.extend(ids);out.duplicates+=rows.len();}
                dust::Verdict::Skipped=>out.skipped+=rows.len(),
                dust::Verdict::Warn(kind)=>{if accept {stripped.push((*first,true,kind))} else {warn.push((*first,kind))}}
                dust::Verdict::New=>fresh.push(*first),
            }
            continue;
        }
        // Rule P6's warning, unless (#1110 N1) the unit is rows the user already accepted: then it is those rows.
        let mut p6=|used:&mut HashSet<i64>,out:&mut Outcome| -> Result<(),SyncError> {
            if let Some(ids)=dust::accepted_twin(c,key,rows,used)? {used.extend(ids);out.duplicates+=rows.len();}
            else if accept {stripped.push((*first,false,""))} else {warn.push((*first,""))}
            Ok(())
        };
        let window=|a:&Binding|->Option<(i64,i64)> {
            if a.kind==5 {let at=chrono::NaiveDateTime::parse_from_str(a.raw["completeTime"].as_str()?,"%Y-%m-%d %H:%M:%S").ok()?.and_utc().timestamp_millis();Some((at-1000,at+1000))}
            else if a.kind==4 {Some((a.at,a.at+600_000))}else{Some((a.at-1000,a.at+1000))}
        };
        let exact = |a:&Binding,e:&Entry| -> bool {
            a.kind == e.entry_type && e.base_currency.as_deref() == Some(&a.coin) &&
                a.after["base_amount"].as_f64().and_then(|v|BigDec::from_f64(v).ok()).is_some_and(|v|v==e.base_amount) && e.group_id.as_deref()==a.group.as_deref() &&
                // The app export writes whole seconds, truncating fractional ledger timestamps.
                e.transacted_at.is_some_and(|t|a.after["transacted_at"].as_str().and_then(|s|crate::codec::parse_time(s).ok()).is_some_and(|stored|stored.timestamp()==t.timestamp())) &&
                e.fee_currency.as_deref()==a.after["fee_currency"].as_str() &&
                e.fee_amount.as_ref().map(BigDec::to_s_f)==a.after["fee_amount"].as_f64().map(|v|BigDec::from_f64(v).map(|d|d.to_s_f())).transpose().ok().flatten()
        };
        let unbound=|e:&&Entry|e.tx_id.as_deref().is_some_and(|id|dust::reserved(id) && !bindings.iter().any(|a|a.tx_id==id));
        let edited=|e:&&Entry|e.tx_id.as_ref().and_then(|id|bindings.iter().find(|a| &a.tx_id==id)).is_some_and(|a|!exact(a,e));
        // Rule P6: no binding here, or an edited amount: warned, or (accepted) written plain.
        if rows.iter().any(|e|unbound(e)||edited(e)) {p6(&mut used,&mut out)?;continue}
        // #1110: a retained dust leg is a dust conversion's (judged whole above), never a plain row's.
        let fits=|a:&Binding,e:&Entry|->bool {
            if a.event.pair_key().is_some() {return false}
            if let Some(id)=&e.tx_id {return id==&a.tx_id && exact(a,e)}
            let same_kind=a.kind==e.entry_type || ([6,7].contains(&a.kind) && [6,7].contains(&e.entry_type));
            same_kind && e.base_currency.as_deref()==Some(&a.coin) && e.transacted_at.is_some_and(|t|window(a).is_some_and(|(from,to)|t.timestamp_millis()>=from && t.timestamp_millis()<=to)) &&
                BigDec::parse(&a.amount).is_ok_and(|n|if a.kind==5 {a.raw["transactionFee"].as_str().and_then(|v|BigDec::parse(v).ok()).is_some_and(|fee|e.base_amount==&n+&fee)}else{e.base_amount==n})
        };
        // PLAN-710-importmem E3: one leg at a time; the first leg two bindings fit is the ambiguity, the rest unread.
        let (mut one,mut several)=(Vec::with_capacity(rows.len()),false);
        for e in rows.iter() {let mut fit=bindings.iter().filter(|a|fits(a,e));let first=fit.next();if fit.next().is_some() {several=true;break} one.push(first);}
        let candidates:Vec<Vec<&Binding>>=if several {vec![vec![],vec![]]} else {one.into_iter().collect::<Option<Vec<_>>>().map_or_else(Vec::new,|pair|vec![pair])};
        // Rule P6: more than one retained candidate: warned, or (accepted) written plain.
        if candidates.len()>1 {p6(&mut used,&mut out)?;continue}
        if let Some(pair)=candidates.first() {
            if pair.iter().any(|a|a.suppressed) {if pair.iter().any(|a|!a.suppressed){return Err(refused("partial suppressed pair"))}out.skipped+=rows.len();continue}
            // Rule P6: a retained event another unit of the file already matched cannot be this unit too: warned, or
            // (accepted) written plain.
            if pair.iter().any(|a|used.contains(&a.row_id)) {p6(&mut used,&mut out)?;continue}
            used.extend(pair.iter().map(|a|a.row_id));
            for a in pair {let row=match image(c,a.row_id) {
                Ok(row)=>row,
                Err(rusqlite::Error::QueryReturnedNoRows)=>return Err(refused("CSV alias points to deleted row")),
                Err(error)=>return Err(error.into()),
            };
                if !owned(&row,key) || row["tx_id"]!=a.tx_id || row["group_id"]!=json!(a.group) {return Err(refused("CSV alias changed"))}
                let mut raw:Value=serde_json::from_str(row["raw_data"].as_str().ok_or_else(||refused("missing CSV candidate raw data"))?).map_err(|_|refused("unreadable CSV candidate raw data"))?;
                if let Some(raw)=raw.as_object_mut(){raw.remove("file_twin_at");}
                if !a.event.legacy(&raw,a.at).is_ok_and(|e|e.equivalent(&a.event)) {return Err(refused("CSV candidate identity changed"))}
            }
            out.duplicates+=rows.len();continue;
        }
        // Partial evidence must not fall through to the per-leg matcher (an unmatched leg cannot exclude a suppression
        // with missing evidence).
        if bindings.iter().any(|a|a.suppressed && rows.iter().any(|e| {
            (a.kind==e.entry_type || ([6,7].contains(&a.kind) && [6,7].contains(&e.entry_type))) &&
            e.base_currency.as_deref().is_none_or(|coin|coin==a.coin) &&
            e.transacted_at.is_none_or(|t|window(a).is_none_or(|(from,to)|t.timestamp_millis()>=from && t.timestamp_millis()<=to))
        })) {
            // A unit a suppressed event of the stored history could be, no binding proving it: the file's statement, warned
            // (rule P6), or (accepted) written plain.
            p6(&mut used,&mut out)?;continue;
        }
        fallback.extend(rows.iter().map(|e|(*e).clone()));
    }
    if !warn.is_empty() {return Err(SyncError(format!("{WARN}{}",warn.iter().map(|(n,kind)|format!("{unit}:{n}{kind}")).collect::<Vec<_>>().join(","))))}
    let rows_of=|first:&usize|units.iter().find(|(n,_)|n==first).map(|(_,rows)|rows.clone()).unwrap_or_default();
    for first in &fresh {dust::insert_new(c,key,&rows_of(first),origin,&mut used,now)?;out.imported+=2;mark(c,now)?;invalidate(c,key.user_id)?;}
    // #1110: rows this run claimed or wrote are no evidence for a later pass.
    let taken=|used:&HashSet<i64>| -> Result<HashSet<i64>,SyncError> {
        let mut s=c.prepare("SELECT id FROM account_transactions WHERE id>?1")?;
        let mut taken:HashSet<i64>=s.query_map([max_id],|r|r.get(0))?.collect::<Result<_,_>>()?;taken.extend(used.iter().copied());Ok(taken)
    };
    // Keep the ledger's stored-row and repeat counters for the whole file.
    if !fallback.is_empty() {
        let before=c.total_changes();let result=ledger::store_file_besides(c,key,fallback,origin,&taken(&used)?,now)?;
        out.imported+=result.imported;out.duplicates+=result.duplicates;out.skipped+=result.skipped;
        if c.total_changes()!=before {mark(c,now)?;invalidate(c,key.user_id)?;}
    }
    // The accepted units, their retained ids stripped: plain file rows a later API read never pairs with (rule Q3).
    let mut plain=vec![];
    for (first,dust,_) in &stripped {
        let rows=rows_of(first);
        if *dust {out.imported+=dust::insert_accepted(c,key,&rows,&mut used,now)?;mark(c,now)?;invalidate(c,key.user_id)?;}
        else {plain.extend(rows.iter().map(|e|Entry{tx_id:None,..(*e).clone()}));}
    }
    if !plain.is_empty() {
        let before=c.total_changes();let result=ledger::store_file_besides(c,key,plain,crate::tracker::import::BINANCE_ACCEPTED,&taken(&used)?,now)?;
        out.imported+=result.imported;out.duplicates+=result.duplicates;out.skipped+=result.skipped;
        if c.total_changes()!=before {mark(c,now)?;invalidate(c,key.user_id)?;}
    }
    Ok((out,stripped.into_iter().map(|(n,_,kind)|format!("{unit}:{n}{kind}")).collect()))
}

