//! Network work never owns the database lock. Only raw JSON and request descriptions cross threads.
use super::service::{Load,Work};
use crate::figures::{at::At,budget,db,page_market::{Cache,FxDeps,FxSnapshot,Producer,Reader}};
use crate::venue::http::{self,HttpRequest,HttpResponse,ReqwestTransport,Transport,TransportError};
use crate::web::{App,WebError};
use crate::crypto::Credentials;
use crate::tracker::cache::Sales;
use rusqlite::{Connection,OptionalExtension};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone,Default)]
pub enum Source { #[default] Live, Disabled, Script(Value),
    /// `Script`, recording the key of every request it answers, in order (for tests that count requests).
    Counted(Value,std::sync::Arc<std::sync::Mutex<Vec<String>>>) }
#[derive(Clone)]
/// Ready: the cache, its stamp, the revision it was prepared against, where the database stood when that revision was
/// read (`unchanged_since`), if on the connection that renders it, and until when (Unix seconds) its figures may be shown.
/// Stale: the last ready figures, filled for an earlier revision (the cache, its stamp, that revision, until when), shown
/// while the fill for the current one runs or waits, as 2.x shows a bot's cached figures until its recompute
/// overwrites them. Only the bots whose own rows are as they were then are shown (`stale_shown`).
pub enum Snapshot { Cold, Failed(Option<&'static str>), Ready(Cache,At,u64,Option<Mark>,i64), Stale(Cache,At,u64,i64) }
/// `credentials`: the Alpaca key market data is read with, if the account has one that can be read. `producer`: what its
/// figures are made under (`Producer`), and `identity` the same as the service keys accounts by: `[user, stamp, ibkr]` with a
/// key, `[user, "no-alpaca", key, ibkr]` without one (`ibkr`: the IBKR key's stamp, or null).
pub(crate) struct Info { identity:String,revision:u64,mark:Mark,pub(crate) credentials:Option<Credentials>,pub(crate) producer:Producer }
/// Where a connection's view of the database stands: what other connections committed (`PRAGMA data_version`) and what
/// it wrote itself (total changes). Equal on that connection, nothing was written in between.
pub type Mark=(i64,u64);
fn mark(c:&Connection)->Result<Mark,rusqlite::Error> { Ok((c.query_row("PRAGMA data_version",[],|r|r.get(0))?,c.total_changes())) }
/// What this account's figures were filled for, as values: the rows 2.x's metrics cache is recomputed for (a bot's
/// transactions, and the bot: its settings, status, venue, restatement, and the operation flags that hide its Sell and
/// Redeploy controls), the account's own rows the figures read, and the reference data they read: the account's
/// tickers (the composition's, wherever listed, and its venues' listings of the assets the bots' settings, compositions
/// and orders name or that the orders were placed under), what the split rows' names resolve to (`splits::lookups`), and
/// the assets all of these, the ledger and the balances name. Never a venue's whole listing: a sync rewrites thousands
/// of rows no figure of this account reads. Left out as well: `updated_at`, the rest of a bot's transient bookkeeping,
/// and what a sync rewrites that no figure reads (a market cap, an ATH). An index bot also reads its venue's other
/// tradable listings in its quote (`db::tickers`): what it asks the market for, and the coarsest quote precision among
/// them; only those of its holdings are here.
/// The scheduler records every job run (app_configs) and its syncs rewrite the reference data all the time, and a
/// whole-database revision never held figures from one page load to the next. A replay (`Service::latest`) is checked
/// against this alone, so anything a figure reads belongs here.
/// Also how many rows it read, for the tests that hold it to the account's own.
/// The resolved split names' asset ids as one compound-select term. A ` UNION VALUES` per id grows the statement with
/// every name: SQLite's 500-term limit where it is set, and where it is not, a parser that runs out of stack (5,000 terms
/// abort the process), on every page that loads figures.
fn ids_source(ids:impl Iterator<Item=i64>)->String {
    let ids:Vec<String>=ids.map(|id|id.to_string()).collect();
    if ids.is_empty(){String::new()}else{format!(" UNION SELECT CAST(value AS INTEGER) FROM json_each('[{}]')",ids.join(","))}
}

fn hash_value(value:rusqlite::types::ValueRef<'_>,hash:&mut impl std::hash::Hasher) {
    use rusqlite::types::ValueRef;
    use std::hash::Hash;
    match value {
        ValueRef::Null=>0u8.hash(hash),
        ValueRef::Integer(v)=>(1u8,v).hash(hash),
        ValueRef::Real(v)=>(2u8,v.to_bits()).hash(hash),
        ValueRef::Text(v)|ValueRef::Blob(v)=>(3u8,v).hash(hash),
    }
}
/// What kept figures show besides their numbers, as values: the account's row and its wash-sale locks (`user`), and per
/// bot its row with the operation flags, its index membership, and the listings of what it holds on its venue, whose
/// minimum sizes decide its Sell links (holdings::render, 2.x's sellable_holdings) (`bots`: id → [hash, has a
/// submitted order, deleted]). 2.x renders these on
/// every request around a bot's cached numbers; kept figures carry them rendered, so stale figures are shown only for
/// the bots whose own values are as they were (`stale_shown`).
// ponytail: a whole bot's row, not the columns its panels read; a write to any column shows that bot loading until refilled.
// The listings are found from the bot's distinct traded assets and names, each by its venue's index: an OR of three
// subqueries in the tickers' WHERE ran them once per listing of the venue, seconds on a real account.
fn shape(c:&Connection,user:i64)->Result<Value,rusqlite::Error> {
    use std::hash::Hasher;
    let unread=["updated_at","transient_data","display_currency"];
    let mut account=std::hash::DefaultHasher::new();
    for sql in ["SELECT * FROM users WHERE id=?1","SELECT * FROM wash_sale_locks WHERE user_id=?1 ORDER BY id"] {
        let mut statement=c.prepare(sql)?;
        let kept:Vec<usize>=statement.column_names().iter().enumerate().filter(|(_,column)|!unread.contains(*column)).map(|(i,_)|i).collect();
        let mut rows=statement.query([user])?;
        while let Some(row)=rows.next()? { for &i in &kept { hash_value(row.get_ref(i)?,&mut account); } }
        account.write_u8(0xff);
    }
    let mut statement=c.prepare(&format!("SELECT b.*,CASE WHEN json_valid(b.transient_data) THEN json_array(json_extract(b.transient_data,'$.rebalance_pending'),\
        json_extract(b.transient_data,'$.liquidation_resolved_orders'),json_extract(b.transient_data,'$.liquidation_pending'),json_extract(b.transient_data,'$.liquidation_selling_since'),json_extract(b.transient_data,'$.redeploy_pending'),json_extract(b.transient_data,'$.rust_redeploy_request'),json_extract(b.transient_data,'$.rust_rebalance_resolution'),json_extract(b.transient_data,'$.rust_placement'),json_extract(b.transient_data,'$.rebalance_below_minimum_at')) END AS operations__, \
        (SELECT json_group_array(json_array(asset_id,ticker_id,in_index,target_allocation)) FROM (SELECT * FROM bot_index_assets WHERE bot_id=b.id ORDER BY id)) AS members__, \
        (SELECT json_group_array(json_array(id,base,base_asset_id,quote_asset_id,minimum_base_size,minimum_quote_size,available,trading_enabled,base_decimals,quote_decimals,price_decimals)) FROM (SELECT * FROM tickers t \
          WHERE t.exchange_id=b.exchange_id AND t.id IN (\
            SELECT x.id FROM (SELECT DISTINCT base_asset_id a FROM transactions WHERE bot_id=b.id) o JOIN tickers x ON x.exchange_id=b.exchange_id AND x.base_asset_id=o.a \
            UNION SELECT x.id FROM (SELECT DISTINCT base n FROM transactions WHERE bot_id=b.id) o JOIN tickers x ON x.exchange_id=b.exchange_id AND x.base=o.n \
            UNION SELECT x.id FROM tickers p JOIN tickers x ON x.exchange_id=b.exchange_id AND x.base=p.base WHERE p.exchange_id=b.exchange_id \
              AND b.type IN ('Bots::DcaSingleAsset','Bots::Signal') AND p.base_asset_id=CAST(json_extract(CASE WHEN json_valid(b.settings) THEN b.settings ELSE '{{}}' END,'$.base_asset_id') AS INTEGER) \
              AND p.quote_asset_id=CAST(json_extract(CASE WHEN json_valid(b.settings) THEN b.settings ELSE '{{}}' END,'$.quote_asset_id') AS INTEGER) \
            UNION SELECT ticker_id FROM bot_index_assets WHERE bot_id=b.id) ORDER BY t.id)) AS listings__, \
        EXISTS(SELECT 1 FROM transactions t WHERE t.bot_id=b.id AND t.status={}) AS submitted__ FROM bots b WHERE b.user_id=?1 ORDER BY b.id",crate::enums::TxStatus::Submitted as i64))?;
    let names:Vec<String>=statement.column_names().iter().map(|n|n.to_string()).collect();
    let at=|name:&str|names.iter().position(|n|n==name);
    let (Some(id),Some(status),Some(submitted))=(at("id"),at("status"),at("submitted__")) else { return Ok(Value::Null) };
    let kept:Vec<usize>=(0..names.len()).filter(|i|*i!=submitted&&!unread.contains(&names[*i].as_str())).collect();
    let mut bots=serde_json::Map::new();
    let mut rows=statement.query([user])?;
    while let Some(row)=rows.next()? {
        let mut hash=std::hash::DefaultHasher::new();
        for &i in &kept { hash_value(row.get_ref(i)?,&mut hash); }
        let deleted=row.get::<_,i64>(status)?==crate::enums::BotStatus::Deleted as i64;
        bots.insert(row.get::<_,i64>(id)?.to_string(),serde_json::json!([hash.finish(),row.get::<_,bool>(submitted)?,deleted]));
    }
    Ok(serde_json::json!({"user":account.finish(),"bots":bots}))
}
fn shape_key(revision:u64)->String { serde_json::json!(["shape",revision]).to_string() }
/// Stale figures as a page may show them: none if the account's own values moved; otherwise every bot whose own values
/// are as they were when they were filled, the others left out (their panels show the loading state, as a bot 2.x has
/// no cache for); and the headline only if no bot it would sum was left out, and every bot with an accepted order now
/// has cached figures (User#global_pnl_snapshot: loading while a bot with a submitted order has no cache).
fn stale_shown(mut shown:Value,then:&Value,now:&Value)->Option<Value> {
    if then.is_null() || now.is_null() || then["user"]!=now["user"] { return None; }
    let (Some(before),Some(after))=(then["bots"].as_object(),now["bots"].as_object()) else { return None };
    let moved=|id:&str|before.get(id).map(|v|&v[0])!=after.get(id).map(|v|&v[0]);
    let mut headline=true;
    for id in before.keys().chain(after.keys()) {
        if !moved(id) { continue; }
        let at=after.get(id);
        // One whose rows cannot be read may have traded whatever they say.
        if at.is_none_or(|v|v[2]==true || v[1]==true) || shown["bots"][id.as_str()]["unreadable"]==true { headline=false; }
    }
    // Whatever its row: a live bot with an accepted order now and no cached figures then (none kept, or kept as 2.x
    // would not cache them) holds the headline back, as 2.x's snapshot is loading. Not one whose rows cannot be read: the
    // kept headlines are already held for the filters that show it, and no fill would bring its figures.
    if after.iter().any(|(id,v)|{ let bot=&shown["bots"][id.as_str()]; v[1]==true && v[2]!=true && bot["cached"]!=true && bot["unreadable"]!=true }) { headline=false; }
    if let Some(bots)=shown.get_mut("bots").and_then(Value::as_object_mut) { bots.retain(|id,_|!moved(id)); }
    if !headline { if let Some(figures)=shown.as_object_mut() { for key in ["account","account_page","history_loading","scopes"] { figures.remove(key); } } }
    Some(shown)
}

/// `now`: the time the bot sales are read at (they expire).
pub fn revision(c:&Connection,user:i64,now:chrono::DateTime<chrono::Utc>)->Result<(u64,usize),rusqlite::Error> {
    use std::hash::{Hash,Hasher};
    use crate::figures::FiguresError;
    let mut hash=std::hash::DefaultHasher::new();
    let mut read=0;
    // A figure that cannot be computed is a value too: its reason, so long as it holds.
    fn computed<T>(result:Result<T,FiguresError>,hash:&mut impl Hasher)->Result<Option<T>,rusqlite::Error> {
        match result { Ok(v)=>Ok(Some(v)), Err(FiguresError::Sqlite(e))=>Err(e), Err(other)=>{format!("{other:?}").hash(hash);Ok(None)} }
    }
    // The bot sales a sell-only bot's P/L is read from (D-SELL-ONLY-*): an open page refills when the ledger republishes
    // them. What kept figures are held to is `sales_hold`; this is only the refill's trigger.
    "sales".hash(&mut hash);
    computed(budget::within(||crate::figures::basis::dependency(c,user,now)),&mut hash)?.hash(&mut hash);
    // What each split row's name stands for on the venue it was reported on, as the walk of each bot's orders resolves
    // it. A name resolves alike for every bot that traded on its venue: one lookup over the venues of all their
    // submitted orders that name a base (splits::eligibility), read from those columns alone. Parsing the orders whole
    // here cost more than the rest of the fingerprint; an order that fails to parse is in the rows hashed below.
    let eligible=format!("SELECT DISTINCT exchange_id FROM transactions WHERE bot_id IN (SELECT id FROM bots WHERE user_id=?1 AND status!={}) \
        AND status={} AND (trim(base)<>'' OR base_asset_id IS NOT NULL) ORDER BY exchange_id",crate::enums::BotStatus::Deleted as i64,crate::enums::TxStatus::Submitted as i64);
    let venues_traded=c.prepare(&eligible)?.query_map([user],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
    // And where a coin is listed under a split row's name (D-SPLIT-ASSETLESS-SHARED-NAME), per venue: each bot groups
    // over its own venues, so a coin listed on one more venue moves a bot there though the account-wide union stays.
    let (resolved,coin_named):(std::collections::BTreeMap<_,_>,_)=computed(crate::figures::splits::lookups(c,user,&venues_traded),&mut hash)?
        .map(|(_,named,coin_named)|(named.into_iter().collect(),coin_named)).unwrap_or_default();
    "names".hash(&mut hash);
    for entry in &resolved { read+=1; entry.hash(&mut hash); }
    "coin names".hash(&mut hash);
    for entry in &coin_named { read+=1; entry.hash(&mut hash); }
    // #710: the user's duplicate standing decides which accounts' rows and balances are read.
    "standing".hash(&mut hash);
    crate::identity::duplicates(c,user)?.hash(&mut hash);
    let resolved=ids_source(resolved.values().flatten().copied());
    let bots="SELECT id FROM bots WHERE user_id=?1";
    // A split is matched through the listings of the venue each order was placed on (splits::groups), not only the
    // bot's venue now.
    let venues=format!("SELECT exchange_id FROM bots WHERE user_id=?1 UNION SELECT exchange_id FROM transactions WHERE bot_id IN ({bots})");
    // The settings' asset ids as db::bot and pair::load read them (allocations' keys, base_asset_ids, the pair's base, the quote).
    let settings="CASE WHEN json_valid(b.settings) THEN b.settings ELSE '{}' END";
    let named=format!("SELECT CAST(j.value AS INTEGER) FROM bots b, json_each({settings},'$.base_asset_ids') j WHERE b.user_id=?1 \
        UNION SELECT CAST(j.key AS INTEGER) FROM bots b, json_each({settings},'$.allocations') j WHERE b.user_id=?1 \
        UNION SELECT CAST(json_extract({settings},'$.quote_asset_id') AS INTEGER) FROM bots b WHERE b.user_id=?1 \
        UNION SELECT CAST(json_extract({settings},'$.base_asset_id') AS INTEGER) FROM bots b WHERE b.user_id=?1");
    // The account's tickers: a composition member's by its id (db::composition_minimum), and the listings on the
    // account's venues of what it trades or traded (db::tickers, db::pair_ticker, db::listings), or of a holding known only
    // by the name its orders were placed under (live::ticker_for_key).
    let traded=format!("{named} UNION SELECT asset_id FROM bot_index_assets WHERE bot_id IN ({bots}) UNION SELECT base_asset_id FROM transactions WHERE bot_id IN ({bots}){resolved}");
    // A holding recorded before its orders stored their asset is known by the name they were placed under: a scan of
    // the venue's listing, made only for those names.
    let spelled=format!("SELECT base FROM transactions WHERE bot_id IN ({bots}) AND base_asset_id IS NULL");
    let mut tickers=format!("SELECT ticker_id FROM bot_index_assets WHERE bot_id IN ({bots}) UNION SELECT id FROM tickers WHERE exchange_id IN ({venues}) AND base_asset_id IN ({traded})");
    if c.query_row(&format!("SELECT EXISTS({spelled})"),[user],|r|r.get(0))? { tickers+=&format!(" UNION SELECT id FROM tickers WHERE exchange_id IN ({venues}) AND base IN ({spelled})"); }
    // A pair's chart logos are every listing of its venue spelled as one of its keys, whatever asset that listing is of
    // (chart::pair_page): its ticker's base, and the base of each buy it charts by its own spelling.
    let pair_keys=format!("SELECT t.base FROM bots b JOIN tickers t ON t.exchange_id=b.exchange_id \
        AND t.base_asset_id=CAST(json_extract({settings},'$.base_asset_id') AS INTEGER) AND t.quote_asset_id=CAST(json_extract({settings},'$.quote_asset_id') AS INTEGER) \
        WHERE b.user_id=?1 AND b.type IN ('Bots::DcaSingleAsset','Bots::Signal') \
        UNION SELECT base FROM transactions WHERE bot_id IN (SELECT id FROM bots WHERE user_id=?1 AND type IN ('Bots::DcaSingleAsset','Bots::Signal')) AND status={} AND side={}",
        crate::enums::TxStatus::Submitted as i64,crate::enums::TxSide::Buy as i64);
    if c.query_row(&format!("SELECT EXISTS({pair_keys})"),[user],|r|r.get(0))? { tickers+=&format!(" UNION SELECT id FROM tickers WHERE exchange_id IN ({venues}) AND base IN ({pair_keys})"); }
    // Ids read once, as literals: each query below that names them would otherwise read them again (the account's
    // ledger, three times over for the assets).
    let literal=|sql:&str|->Result<String,rusqlite::Error> {
        let ids=c.prepare(sql)?.query_map([user],|r|r.get::<_,Option<i64>>(0))?.filter_map(Result::transpose)
            .map(|id|id.map(|id|id.to_string())).collect::<Result<Vec<_>,_>>()?.join(",");
        Ok(if ids.is_empty(){"NULL".to_string()}else{ids})
    };
    let tickers=literal(&tickers)?;
    let assets=literal(&format!("SELECT base_asset_id FROM tickers WHERE id IN ({tickers}) UNION SELECT quote_asset_id FROM tickers WHERE id IN ({tickers}) \
        UNION {traded} UNION SELECT quote_asset_id FROM transactions WHERE bot_id IN ({bots}) \
        UNION SELECT asset_id FROM exchange_account_balances WHERE user_id=?1 \
        UNION SELECT base_asset_id FROM account_transactions WHERE user_id=?1 UNION SELECT asset_id FROM wash_sale_locks WHERE user_id=?1"))?;
    // A conversion reads an asset by its symbol alone, upper-cased (totals::exchange_rate, db::asset_by_symbol): any
    // asset under one of these symbols as stored or upper-cased, under USD (what the figures convert into), and under the
    // currency the account is shown in, as any of the offered ones: a switch between them is no new revision. By the
    // symbol index: assets has no index on its category.
    let offered:String=crate::web::tracker::fx::offered().map(|code|format!("UNION SELECT '{code}' ")).collect();
    let assets=format!("SELECT id FROM assets WHERE id IN ({assets}) UNION SELECT id FROM assets WHERE symbol IN (SELECT symbol FROM assets WHERE id IN ({assets}) \
        UNION SELECT upper(symbol) FROM assets WHERE id IN ({assets}) UNION SELECT 'USD' {offered})");
    // The display currency is applied as the figures are shown (`render`), never part of them.
    let unread:&[&str]=&["updated_at","transient_data","ath","ath_updated_at","market_cap","market_cap_rank","circulating_supply","display_currency"];
    // An install before #710's account tables has no memberships to read.
    let memberships=crate::engine::rules::table_exists(c,"exchange_account_transactions")?&&crate::engine::rules::table_exists(c,"exchange_account_bots")?;
    let sets=[
        ("SELECT * FROM users WHERE id=?1".to_string(),"users"),
        ("SELECT * FROM bots WHERE user_id=?1 ORDER BY id".to_string(),"bots"),
        // Of a bot's transient data, only what the figures read: the operation flags, the rebalance rule's below-minimum flag
        // (its drift readout), and whether it parses.
        ("SELECT id,json_valid(transient_data),CASE WHEN json_valid(transient_data) THEN json_array(json_extract(transient_data,'$.rebalance_pending'),\
          json_extract(transient_data,'$.liquidation_resolved_orders'),json_extract(transient_data,'$.liquidation_pending'),json_extract(transient_data,'$.liquidation_selling_since'),json_extract(transient_data,'$.redeploy_pending'),json_extract(transient_data,'$.rust_redeploy_request'),\
          json_extract(transient_data,'$.rust_rebalance_resolution'),json_extract(transient_data,'$.rust_placement'),json_extract(transient_data,'$.rebalance_below_minimum_at')) END FROM bots WHERE user_id=?1 ORDER BY id".to_string(),"operations"),
        (format!("SELECT * FROM transactions WHERE bot_id IN ({bots}) ORDER BY id"),"transactions"),
        (format!("SELECT * FROM bot_index_assets WHERE bot_id IN ({bots}) ORDER BY id"),"bot_index_assets"),
        ("SELECT * FROM wash_sale_locks WHERE user_id=?1 ORDER BY id".to_string(),"wash_sale_locks"),
        (format!("SELECT * FROM exchanges WHERE id IN ({venues}) ORDER BY id"),"exchanges"),
        (format!("SELECT * FROM tickers WHERE id IN ({tickers}) ORDER BY id"),"tickers"),
        (format!("SELECT * FROM assets WHERE id IN ({assets}) ORDER BY id"),"assets"),
        // The ledger is read for its split rows (db::split_rows: every field of them) and for the assets its rows name
        // under each symbol (db::account_classes); a row edited in place into or out of either changes these.
        // #710: each split row's account too (a bot reads its accounts' rows, `splits::bot_rows`), and which accounts the
        // bots and their orders are on; the classes and balances as `db::account_classes` reads them (every account's).
        (format!("SELECT a.id,a.exchange_id,a.base_currency,a.base_asset_id,a.raw_data,a.transacted_at,{} FROM account_transactions a WHERE a.user_id=?1 AND a.entry_type={} \
                  AND CASE WHEN json_valid(a.raw_data) THEN json_extract(a.raw_data,'$.corporate_action') END='split' ORDER BY a.id",
                 crate::venue_ids::Scope::install(c)?.member_sql("a"),crate::figures::db::ADJUSTMENT),"splits"),
        ("SELECT DISTINCT base_currency,base_asset_id FROM account_transactions WHERE user_id=?1 ORDER BY 1,2".to_string(),"ledger classes"),
        ("SELECT DISTINCT asset_id FROM exchange_account_balances WHERE user_id=?1 ORDER BY 1".to_string(),"balances"),
        (if memberships {format!("SELECT m.transaction_id,m.account_id FROM exchange_account_transactions m WHERE m.transaction_id IN (SELECT id FROM transactions WHERE bot_id IN ({bots})) ORDER BY 1")} else {"SELECT NULL WHERE ?1 IS NULL".into()},"order accounts"),
        (if memberships {format!("SELECT m.bot_id,m.account_id FROM exchange_account_bots m WHERE m.bot_id IN ({bots}) ORDER BY 1")} else {"SELECT NULL WHERE ?1 IS NULL".into()},"bot accounts"),
        // An index reads every tradable listing of its venue in its quote (db::tickers): their coarsest quote precision
        // rounds its chart (chart::quote_decimals), and their tickers are what it asks the market for (`symbols`). Per
        // quote on each index's venue, one aggregate over the venue's index: their coarsest and finest precision, and
        // each one's id and ticker in id order. A held one's whole row is in the tickers above.
        (format!("SELECT exchange_id,quote_asset_id,min(quote_decimals),max(quote_decimals),group_concat(id||char(30)||ticker,char(31) ORDER BY id) FROM tickers \
          WHERE exchange_id IN (SELECT exchange_id FROM bots WHERE user_id=?1 AND {follows}) AND available=1 AND trading_enabled=1 \
          GROUP BY exchange_id,quote_asset_id ORDER BY 1,2",follows=crate::engine::index::FOLLOWS_INDEX_SQL),"index listings"),
    ];
    for (sql,name) in sets {
        let mut statement=c.prepare(&sql)?;
        let kept:Vec<usize>=statement.column_names().iter().enumerate().filter(|(_,column)|!unread.contains(*column)).map(|(i,_)|i).collect();
        let user:&[&dyn rusqlite::ToSql]=&[&user];
        let mut rows=statement.query(&user[..statement.parameter_count()])?;
        name.hash(&mut hash);
        while let Some(row)=rows.next()? {
            read+=1;
            for &i in &kept { hash_value(row.get_ref(i)?,&mut hash); }
        }
    }
    Ok((hash.finish(),read))
}
/// What the account's figures are made under, read in one transaction. Every account has figures (2.x prices every
/// venue's bots with no Alpaca key); one without a usable key reads every other venue, and its Alpaca reads are settled
/// failures (its Alpaca bots stale). A failure to read the key is the read's failure: the caller's retry keeps the demand.
/// An undecryptable key (this install's configuration, not a passing fault) is no usable key.
pub(crate) fn read_info(c:&Connection,app:&App,user:i64)->Result<Info,WebError> {
    if c.is_autocommit(){let tx=c.unchecked_transaction()?;let out=read_info(&tx,app,user)?;tx.commit()?;return Ok(out)}
    let id:Option<i64>=c.query_row(crate::figures::page_market::ALPACA_KEY,[user],|r|r.get(0)).optional()?;
    let version=match id { Some(id)=>crate::engine::model::credential_version_by_id(c,id)?, None=>None };
    let credentials=match (id,&version) {
        (Some(id),Some(_))=>crate::sync::credentials_from_columns(&app.cipher,id,&crate::sync::credential_columns(c,id)?).ok(),
        _=>None,
    };
    // The IBKR key's login reads IBKR's market data (`ibkr_wire`): adding, replacing or removing it changes both.
    let ibkr_id:Option<i64>=c.query_row(&crate::figures::page_market::ibkr_key_sql(c)?,[user],|r|r.get(0)).optional()?;
    let ibkr=crate::figures::page_market::KeyRow::new(user,match ibkr_id { Some(id)=>crate::engine::model::credential_version_by_id(c,id)?, None=>None });
    let (identity,producer,credentials)=match (credentials,version) {
        (Some(credentials),Some(version))=>(serde_json::json!([user,version.cache_stamp(),ibkr.stamp()]),Producer::alpaca_key(version),Some(credentials)),
        // The version of a key it cannot read is part of it: removing or replacing that key changes the identity, and the
        // service refills instead of serving figures whose producer no longer holds.
        (_,key)=>(serde_json::json!([user,crate::engine::model::NO_ALPACA_IDENTITY,key.as_ref().map(|k|k.cache_stamp()),ibkr.stamp()]),Producer::no_alpaca(user,key),None),
    };
    let producer=producer.with_ibkr(ibkr);
    let revision=revision(c,user,app.now())?.0;
    Ok(Info{identity:identity.to_string(),revision,mark:mark(c)?,credentials,producer})
}
/// `alpaca`: whether `real` carries an Alpaca key. Without one, Alpaca's market data is a settled failure: never sent.
/// Whether `base` is the host of a venue whose market data the figures read (any but Alpaca's).
fn venue_host(base:&str)->bool { crate::venue::registry::ROWS.iter().any(|row|row.figures.is_some()&&!row.base.is_empty()&&row.base==base) }
/// Each venue's public market data, as its Exchange reads it: through the install's egress for that venue (ExchangeProxy.for
/// by its name_id, `venue::live::egress`), unsigned (public endpoints carry no key), on its own wire. An egress that cannot be
/// had (an unusable proxy) is that venue's settled failure, never a direct connection.
pub(crate) fn venue_egresses(c:&rusqlite::Connection,cipher:&crate::crypto::Cipher)->Vec<(&'static str,Result<ReqwestTransport,String>)> {
    use crate::venue::registry::Figures;
    crate::venue::registry::ROWS.iter().filter_map(|row|{
        let wire=match row.figures? { Figures::Kucoin=>|client|ReqwestTransport::kucoin(client,String::new(),String::new(),String::new()), Figures::Binance=>|client|ReqwestTransport::binance(client,String::new(),String::new()), Figures::Kraken=>|client|ReqwestTransport::new(client,String::new(),String::new()).kraken(),
            Figures::Mexc=>|client|ReqwestTransport::mexc(client,String::new(),String::new()), Figures::Bitrue=>|client|ReqwestTransport::bitrue(client,String::new(),String::new()),
            Figures::Bingx=>|client|ReqwestTransport::bingx(client,String::new(),String::new()), Figures::Bitvavo=>|client|ReqwestTransport::bitvavo(client,String::new(),String::new()),
            Figures::Bitget=>|client|ReqwestTransport::bitget(client,String::new(),String::new(),String::new()), Figures::Bybit=>|client|ReqwestTransport::bybit(client,String::new(),String::new()),
            Figures::Gemini=>|client|ReqwestTransport::gemini(client,String::new(),String::new()), Figures::Hyperliquid=>|client|ReqwestTransport::hyperliquid(client,String::new(),String::new()),
            Figures::Coinbase=>|client|ReqwestTransport::coinbase(client,String::new(),String::new()),
            Figures::Okx=>|client|ReqwestTransport::okx(client,String::new(),String::new(),String::new()),
            // IBKR's market data is signed per login (`ibkr_wire`): it has no public wire.
            Figures::Alpaca|Figures::Ibkr=>return None };
        let egress=crate::venue::live::egress(c,cipher,&|k|std::env::var(k).ok(),row.name_id,&http::client());
        Some((row.base,egress.map(|(client,proxy)|wire(client).with_sensitive_values(proxy.into_iter().collect()))))
    }).collect()
}
/// The account's IBKR login for IBKR's market data (Ibkr plan F1): its user, the host its session is sent to, and its
/// transport and login, or why it has none.
pub(crate) struct IbkrWire { user:i64,base:String,live:Result<(ReqwestTransport,std::sync::Arc<crate::venue::ibkr::Login>,crate::engine::model::CredentialVersion),String>,reads:Option<crate::venue::ibkr_account::Reads> }
/// User `user`'s IBKR trading key, as a login through the install's egress for IBKR; None without a key.
pub(crate) fn ibkr_wire(c:&rusqlite::Connection,cipher:&crate::crypto::Cipher,user:i64,base:String)->Option<IbkrWire> {
    let id:i64=c.query_row(&crate::figures::page_market::ibkr_key_sql(c).ok()?,[user],|r|r.get(0)).optional().ok().flatten()?;
    let mut reads=None;
    let live=(||->Result<_,String>{
        let (credentials,version)=crate::sync::credentials_with_version(c,cipher,id).map_err(|_|"the IBKR key is unreadable")?;
        // #710 7b rule 12: the gate's database and login (a market-data hold has no accounts read: 12b).
        reads=crate::venue::ibkr_account::reads(c,cipher,&credentials);
        let material=credentials.ibkr.ok_or("the IBKR connection is incomplete")?;
        let login=crate::venue::ibkr::login(&version,&material).map_err(|_|"the IBKR connection is incomplete")?;
        let (client,_)=crate::venue::live::egress(c,cipher,&|k|std::env::var(k).ok(),"ibkr",&http::client())?;
        Ok((ReqwestTransport::ibkr(client,login.clone()),login,version))
    })();
    Some(IbkrWire{user,base,live,reads})
}
/// `venues`: each venue's public market data by its host (`with_venues`).
pub(crate) struct Wire { real:ReqwestTransport,alpaca:bool,venues:Vec<(&'static str,Result<ReqwestTransport,String>)>,ibkr:Option<IbkrWire>,source:Source,origin:Option<crate::engine::model::CredentialVersion>,compute:Option<std::sync::Arc<tokio::sync::Semaphore>> }
impl Wire {
    pub(crate) fn with_origin(mut self,origin:crate::engine::model::CredentialVersion)->Self { self.origin=Some(origin);self }
    pub(crate) fn new(credentials:&Credentials,source:Source)->Self { Wire{real:ReqwestTransport::new(http::client(),credentials.key.clone(),credentials.secret.clone()).with_sensitive_values(credentials.redaction_values.clone()),alpaca:true,venues:vec![],ibkr:None,source,origin:None,compute:None} }
    /// The wire of an account's figures: its Alpaca key if it has a usable one (`Info`), and none otherwise.
    pub(crate) fn of(credentials:Option<&Credentials>,source:Source)->Self {
        match credentials { Some(credentials)=>Self::new(credentials,source), None=>Wire{real:ReqwestTransport::new(http::client(),String::new(),String::new()),alpaca:false,venues:vec![],ibkr:None,source,origin:None,compute:None} }
    }
    /// The venues' public market data (`venue_egresses`).
    pub(crate) fn with_venues(mut self,venues:Vec<(&'static str,Result<ReqwestTransport,String>)>)->Self { self.venues=venues;self }
    /// The account's IBKR login (`ibkr_wire`).
    pub(crate) fn with_ibkr(mut self,ibkr:Option<IbkrWire>)->Self { self.ibkr=ibkr;self }
    /// IBKR's market data, live: through the account's session, under its login's lock (`ibkr::read`).
    async fn ibkr_live(&self,r:&HttpRequest)->Result<HttpResponse,TransportError> {
        let unavailable=||TransportError::Permanent("Market data unavailable".into());
        let ibkr=self.ibkr.as_ref().ok_or_else(unavailable)?;
        let (transport,login,version)=ibkr.live.as_ref().map_err(|_|unavailable())?;
        // #710 7b rule 12: nothing is signed for a key that changed or reads another account now.
        let session=crate::venue::ibkr::Session::new(transport,login.clone(),&crate::engine::SystemClock).with_base(&ibkr.base).with_gate(ibkr.reads.clone(),version);
        crate::venue::ibkr::read(&session,r).await
    }
    /// The transport for a request's host: the venue's for a venue the figures read, Alpaca's (with its key) for Alpaca's
    /// market data.
    fn transport(&self,r:&HttpRequest)->Result<&ReqwestTransport,TransportError> {
        if let Some((_,venue))=self.venues.iter().find(|(base,_)|*base==r.base) { venue.as_ref().map_err(|_|TransportError::Permanent("Market data unavailable".into())) }
        else if venue_host(&r.base) { Err(TransportError::Permanent("Market data unavailable".into())) }
        else if self.alpaca { Ok(&self.real) } else { Err(TransportError::Permanent("Market data unavailable".into())) }
    }
    /// Each answer is settled (a pass over the whole body) off the runtime's thread, under the figures' compute permit.
    pub(crate) fn settled_under(mut self,compute:std::sync::Arc<tokio::sync::Semaphore>)->Self { self.compute=Some(compute);self }
    /// A live answer as `ReqwestTransport::settle` settles it (checked and scrubbed); a scripted one scrubbed as a live
    /// body is. Off the runtime's thread when the fill says so (`settled_under`).
    async fn settle(&self,transport:&ReqwestTransport,reply:HttpResponse,live:bool)->Result<HttpResponse,TransportError> {
        let real=transport.clone();
        let work=move||if live { real.settle(reply) } else { HttpResponse{status:reply.status,body:real.redact_diagnostic(&reply.body)} };
        let Some(compute)=&self.compute else { return Ok(work()) };
        let permit=compute.clone().acquire_owned().await.map_err(|_|TransportError::Permanent("Market data unavailable".into()))?;
        tokio::task::spawn_blocking(move||{ let _permit=permit; work() }).await.map_err(|_|TransportError::Permanent("Market data unavailable".into()))
    }
}
impl Transport for Wire {
    fn producer(&self)->Option<crate::engine::model::CredentialVersion>{self.origin.clone()}
    fn redact_diagnostic(&self,text:&str)->String{self.real.redact_diagnostic(text)}
    /// A live Binance read's gate (`venue::gate`), for the history sweep that yields to it (`sync::venue_history::Watched`).
    fn gate(&self,base:&str)->Option<std::sync::Arc<crate::venue::gate::Gate>>{ (matches!(self.source,Source::Live) && crate::venue::binance::is_host(base)).then(||crate::venue::gate::of(base)) }
    /// An IBKR answer the account's login gave is noted for its subscription (`note_ibkr_answer`).
    async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError> {
        let reply=self.send_unnoted(r).await;
        if let (Ok(reply),Some(ibkr))=(&reply,&self.ibkr) {
            if r.base==crate::venue::ibkr::URL && (200..300).contains(&reply.status) { crate::figures::page_market::note_ibkr_answer(ibkr.user,r,&reply.body); }
        }
        reply
    }
    async fn send_limited(&self,r:&HttpRequest,limit:usize)->Result<HttpResponse,TransportError>{
        if matches!(self.source,Source::Live) && r.base!=crate::venue::ibkr::URL { let transport=self.transport(r)?; return self.settle(transport,transport.send_unsettled(r,limit).await?,true).await; }
        let reply=self.send(r).await?;
        if reply.body.len()>limit{Err(TransportError::Permanent("Market data unavailable".into()))}else{Ok(reply)}
    }
}
impl Wire {
    async fn send_unnoted(&self,r:&HttpRequest)->Result<HttpResponse,TransportError> {
        match &self.source {
            Source::Live if r.base==crate::venue::ibkr::URL=>self.ibkr_live(r).await,
            Source::Live=>{ let transport=self.transport(r)?; self.settle(transport,transport.send_unsettled(r,http::MAX_BODY).await?,true).await },
            Source::Disabled=>Err(TransportError::Permanent("Market data unavailable".into())),
            Source::Script(script)|Source::Counted(script,_)=>{
                // No Alpaca key: Alpaca's market data is refused before it is asked for, as on the live wire.
                if !venue_host(&r.base) && !self.alpaca { return Err(TransportError::Permanent("Market data unavailable".into())); }
                // Market data is scripted by the parameters that pick a series; any other host by its whole sorted query.
                let host=r.base.split_once("://").map_or(r.base.as_str(),|(_,h)|h);
                let data=host=="data.alpaca.markets";
                let mut picked:Vec<_>=r.query.iter().filter(|(k,_)|!data||r.path.ends_with("/bars")&&(*k=="adjustment"||*k=="page_token"||*k=="symbols")).collect();
                if !data{picked.sort();}
                let suffix=if picked.is_empty(){String::new()}else{format!("?{}",picked.iter().map(|(k,v)|format!("{k}={v}")).collect::<Vec<_>>().join("&"))};
                let key=format!("{} {host}{}{suffix}",r.method,r.path);
                // A POST's body is part of its key, as in the figures' parity wire (Hyperliquid's reads are all POST /info).
                let key=match &r.body { Some(body)=>format!("{key} {body}"), None=>key };
                if let Source::Counted(_,log)=&self.source { log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(key.clone()); }
                let reply=script.get(&key).ok_or_else(||TransportError::Permanent("Unscripted market request".into()))?;
                if reply["network"].is_string(){return Err(TransportError::NotSent("Market data unavailable".into()));}
                // A test holds an answer back to keep a fill in flight; the live source never reads a script.
                if let Some(ms)=reply["delay_ms"].as_u64(){tokio::time::sleep(Duration::from_millis(ms)).await;}
                self.settle(&self.real,HttpResponse{status:reply["status"].as_u64().unwrap_or(200) as u16,body:reply["body"].as_str().map(str::to_string).unwrap_or_else(||reply["body"].to_string())},false).await
            }
        }
    }
}
pub fn symbols(c:&Connection,user:i64)->Result<Vec<String>,crate::figures::FiguresError>{
    let mut names=std::collections::BTreeSet::new();
    for (id,_) in db::account_bots(c,user)? {
        // The names go to Alpaca's market data, the only venue the reader prices: another venue's (KuCoin's `BTC-USDC`)
        // is an invalid symbol there, and one invalid symbol fails the whole request.
        let (kind,venue):(String,Option<String>)=c.query_row("SELECT b.type,e.type FROM bots b LEFT JOIN exchanges e ON e.id=b.exchange_id WHERE b.id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if venue.as_deref()!=Some("Exchanges::Alpaca") { continue; }
        if matches!(kind.as_str(),"Bots::DcaSingleAsset"|"Bots::Signal"){
            // A pair that cannot be read adds no name: its own figures fail where they are computed, and the other bots'
            // names stand (S0).
            if let Ok(pair)=crate::figures::pair::load(c,id) { for ticker in pair.tickers{names.insert(ticker.ticker);} }
            continue;
        }
        let bot=db::bot(c,id)?;
        for ticker in db::tickers(c,&bot)? { names.insert(ticker.ticker); }
    }
    Ok(names.into_iter().collect())
}
/// Figures CPU work on the builder's own connection, off the runtime's thread, holding the one compute permit
/// (`Service::compute`) until it returns, never on the connection pages use (`App::db`). An in-memory database has no
/// second connection: there the work runs on the page's, still under the permit.
async fn build<T:Send+'static>(app:&App,work:impl FnOnce(&Connection)->Result<T,WebError>+Send+'static)->Result<T,WebError> {
    let permit=app.figure_service.compute().acquire_owned().await.map_err(|e|WebError::Task(e.to_string()))?;
    let path=match app.figure_service.builder_path() {
        Some(path)=>path,
        None=>{ let path=app.db(|c|Ok(c.path().unwrap_or_default().to_string())).await?; app.figure_service.set_builder_path(path.clone()); path }
    };
    if path.is_empty() { return app.db(move|c|{ let _permit=permit; work(c) }).await; }
    let service=app.figure_service.clone();
    tokio::task::spawn_blocking(move||{ let _permit=permit; service.with_builder(work) }).await.map_err(|e|WebError::Task(e.to_string()))?
}
/// Figures rendered for kept use, by (locale, path prefix).
type Rendered=Vec<((String,String),(Value,super::Slots,Option<Sales>),FxDeps)>;
/// The key a publication renders: the account's own locale and its paths (Bot#with_user_locale,
/// ApplicationController#default_url_options).
pub(crate) fn own_key(c:&Connection,user:i64)->Result<(String,String),rusqlite::Error> {
    let chosen:Option<String>=c.query_row("SELECT locale FROM users WHERE id=?1",[user],|r|r.get(0)).optional()?.flatten();
    let locale=crate::web::locale::switch(None,chosen.as_deref());
    Ok((locale.to_string(),crate::web::locale::path(locale,"")))
}
fn kept_key(revision:u64,at:At,locale:&str,prefix:&str)->String { serde_json::json!([revision,at.0,locale,prefix]).to_string() }
/// Kept figures, with the held conversions they read (`fx`): they are shown only while those still hold (`fx_holds`).
/// And the bot sales they were rendered from (`sales`: their stamp, null when none were read): shown only while those hold.
fn kept_value((value,slots,sales):(Value,super::Slots,Option<Sales>),fx:&FxDeps)->std::sync::Arc<Value> {
    std::sync::Arc::new(serde_json::json!({"figures":value,"slots":slots,"fx":fx.to_json(),"sales":sales.as_ref().map(Sales::stamp)}))
}
/// Whether the bot sales kept figures were rendered from are the ones the figures would read now (`basis::dependency`):
/// figures made from sales published mid-fill, or from sales that went cold since (a transfer unlinked, a sync), are not
/// shown, on the Ready path, the Stale path and the queue's pass alike. Unreadable: they do not hold.
// ponytail: a mismatch holds back the whole account's kept figures, not only its sell-only bots'; per bot if that ever shows.
/// Figures that read none (no sell-only bot then) hold without a read: a page showing kept figures reads no orders
/// (figures_warm), and a bot that turns sell-only changed its orders, which the revision and the shape already hold.
fn sales_hold(c:&Connection,user:i64,kept:&Value,now:chrono::DateTime<chrono::Utc>)->bool {
    if kept["sales"].is_null() { return true; }
    matches!(budget::within(||crate::figures::basis::dependency(c,user,now)),Ok(now) if kept["sales"].as_u64()==now)
}
/// The conversions kept figures read (none for a record that names none).
fn kept_fx(kept:&Value)->FxDeps { FxDeps::from_json(&kept["fx"]).unwrap_or_default() }
/// Whether the conversions kept figures read still hold now, for the provider configured now (read on `c`, which must be
/// able to read it: App::db's connection). Figures that read none hold without reading it.
fn fx_holds(c:&Connection,cache:&Cache,deps:&FxDeps,now:i64)->bool {
    if deps.pairs.is_empty() { return true; }
    crate::web::tracker::fx::provider(c).is_ok_and(|(identity,_)|cache.fx_current(deps,&identity,now))
}
/// The fill's computation: its last pass, with every market answer it needs, renders the account's own key and every key
/// of the work it carries, to be kept with the cache (`spawn_fill`).
async fn fill(app:&App,user:i64,cache:&mut Cache,wire:&Wire,now:At,keys:std::collections::BTreeSet<(String,String)>)->Result<Rendered,Option<&'static str>> {
    fill_result(app,user,cache,wire,now,|_,_|Ok(true),move|c,reader|{
        let mut keys=keys.clone();
        keys.insert(own_key(c,user)?);
        let mut out=vec![];
        for (locale,prefix) in keys {
            let rendered=super::kept_account(c,user,reader,now,&locale,&prefix)?;
            // A pass that still lacks market data fetches it first; only the last pass renders every key.
            if reader.pending() { return Ok(vec![]); }
            out.push(((locale,prefix),rendered,reader.fx_deps()));
        }
        Ok(out)
    }).await
}
/// The earliest end (Unix seconds) of a wash-sale lock the account's figures show, after `now`: a held asset's row moves
/// out of the locked table then. Only where the rule applies (holdings::render: enabled, and US, GB or IE, US when blank).
fn lock_deadline(c:&Connection,user:i64,now:At)->Result<Option<i64>,WebError> {
    let (enabled,jurisdiction):(Option<bool>,Option<String>)=c.query_row("SELECT wash_sale_enabled,wash_sale_jurisdiction FROM users WHERE id=?1",[user],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let jurisdiction=jurisdiction.as_deref().filter(|j|!j.trim().is_empty()).unwrap_or("US");
    if enabled!=Some(true) || !["US","GB","IE"].contains(&jurisdiction) { return Ok(None); }
    let mut statement=c.prepare("SELECT buy_locked_until FROM wash_sale_locks WHERE user_id=?1 AND buy_locked_until IS NOT NULL")?;
    let mut earliest:Option<At>=None;
    for until in statement.query_map([user],|r|r.get::<_,String>(0))? {
        // An unreadable deadline ends the figures at once: the next read refills.
        let until=At::from_sql(&until?).unwrap_or(now);
        if until>now { earliest=Some(earliest.map_or(until,|e|e.min(until))); }
    }
    Ok(earliest.map(|at|at.utc().timestamp()))
}
/// Why a failed account's figures are absent, from its stored fills alone: an executed fill whose value is unknown.
fn walk_reason(c:&Connection,user:i64)->Option<&'static str> {
    let fills=budget::within(||->Result<(),crate::figures::FiguresError>{
        for (id,_) in db::account_bots(c,user)?{for order in db::orders(c,id)?{crate::figures::fill::parse(&order)?;}}
        Ok(())
    });
    matches!(fills,Err(crate::figures::FiguresError::NotComputed(ref why)) if why=="executed fill value unavailable").then_some("executed fill value unavailable")
}
/// What a render-only pass came to.
enum Kept { Done, Overtaken, Failed(String), Fx(Vec<(String,String)>) }
/// The render-only pass: keys this ready cache has not kept are rendered from it, with no market request, each under a
/// figure's budget of its own, and kept if no write overtook the pass. `Overtaken`: the revision moved, and a retry fills
/// anew. `Failed`: a key could not be computed against the unchanged revision, which a retry would only repeat.
/// `fx`: the held conversions as they stand (`identity`'s), and `clock` the time now: kept figures whose conversions no
/// longer hold are rendered again. A conversion not held is `Fx`: the queue fetches it and comes back.
#[allow(clippy::too_many_arguments)]
fn keep(c:&Connection,user:i64,cache:&Cache,at:At,prepared:u64,keys:&std::collections::BTreeSet<(String,String)>,fx:&FxSnapshot,identity:&str,clock:i64)->Kept {
    let wall=chrono::DateTime::from_timestamp(clock,0).unwrap_or_default();
    let missing:Vec<&(String,String)>=keys.iter().filter(|(locale,prefix)|cache.kept(&kept_key(prepared,at,locale,prefix)).is_none_or(|kept|!cache.fx_current(&kept_fx(&kept),identity,clock) || !sales_hold(c,user,&kept,wall))).collect();
    if missing.is_empty() { return Kept::Done; }
    let mut asked=std::collections::BTreeSet::new();
    let names=match symbols(c,user) { Ok(names)=>names, Err(e)=>return Kept::Failed(format!("{e:?}")) };
    let (mut out,mut failed)=(vec![],vec![]);
    for (locale,prefix) in missing {
        let (rendered,_)=budget::scope(budget::FIGURE,||{
            let reader=Reader::new(cache,at.utc().timestamp()).with_current(c).with_symbols(names.clone()).with_fx(fx.clone());
            let rendered=super::kept_account(c,user,&reader,at,locale,prefix)?;
            asked.extend(reader.fx_demands());
            if reader.pending() { return Err(crate::figures::FiguresError::NotComputed("Market data unavailable".into())); }
            Ok((rendered,reader.fx_deps()))
        });
        match rendered { Ok((rendered,deps))=>out.push((kept_key(prepared,at,locale,prefix),rendered,deps)), Err(e)=>failed.push(format!("{locale}: {e:?}")) }
    }
    if !asked.is_empty() { return Kept::Fx(asked.into_iter().collect()); }
    match revision(c,user,wall) {
        Ok((now,_)) if now!=prepared=>Kept::Overtaken,
        Ok(_)=>{ for (key,rendered,deps) in out { cache.keep(key,kept_value(rendered,&deps)); } if failed.is_empty() { Kept::Done } else { Kept::Failed(failed.join("; ")) } }
        Err(e)=>Kept::Failed(format!("{e:?}")),
    }
}
/// The MCP caller needs only readiness; the page caller retains a safe reason from computation.
pub(crate) async fn fill_with(app:&App,user:i64,cache:&mut Cache,wire:&Wire,now:At,admit:fn(&Connection,i64)->Result<bool,WebError>,work:impl Fn(&Connection,&Reader<'_>)->bool+Clone+Send+'static)->bool {
    fill_result(app,user,cache,wire,now,admit,move|c,reader|if work(c,reader){Ok(())}else{Err(crate::figures::FiguresError::NotComputed("Market data unavailable".into()))}).await.is_ok()
}
/// Compute, fetch demands and retry at most four times. Only a fixed public reason crosses into
/// failed snapshots: arbitrary provider diagnostics and stored data cannot become page text.
async fn fill_result<T:Send+'static>(app:&App,user:i64,cache:&mut Cache,wire:&Wire,now:At,admit:fn(&Connection,i64)->Result<bool,WebError>,work:impl Fn(&Connection,&Reader<'_>)->Result<T,crate::figures::FiguresError>+Clone+Send+'static)->Result<T,Option<&'static str>> {
    // What an earlier fill had no room for is asked for again (`Cache::admit`); within this fill it stays settled.
    cache.clear_refusals();
    // The account's display rate, applied as the figures are shown (`render`): held by the time they are ready. A dollar
    // account waits for nothing.
    if let Ok(currency)=app.db(move|c|Ok(c.query_row("SELECT display_currency FROM users WHERE id=?1",[user],|r|r.get::<_,String>(0))?)).await {
        let currency=crate::figures::totals::normalized_currency(&currency);
        if currency!="USD" { let _=crate::web::tracker::fx::rate_now(app,&currency,DISPLAY_RATE_WAIT).await; } // allow-swallow: a failure is held; the figures show in USD until a rate holds
    }
    for _ in 0..4 {
        // The held conversions as they stand now, of the provider configured now (read on App::db, which can read it).
        let Ok((identity,config))=app.db(crate::web::tracker::fx::provider).await else { return Err(None) };
        let fx=app.fx_cache.store.snapshot(&identity,app.now().timestamp());
        let snapshot=cache.clone();let work=work.clone();
        let pass=build(app,move|c|{
            if !admit(c,user)? { return Ok(None); }
            // The account is no longer what this fill makes figures for (a key added, replaced or removed): nothing it
            // reads now can be kept, so it stops instead of asking the market again.
            if snapshot.producer().as_ref().is_some_and(|producer|!producer.is_current(c).unwrap_or(false)) { return Ok(None); }
            let result=budget::within(||{
                let names=symbols(c,user)?;
                let reader=Reader::new(&snapshot,now.utc().timestamp()).with_current(c).with_symbols(names).with_fx(fx);
                let result=work(c,&reader);
                let pending=reader.pending();
                let (out,reason)=match result {
                    Ok(out)=>(Some(out).filter(|_|!pending),None),
                    Err(crate::figures::FiguresError::NotComputed(reason)) if reason=="Currency conversion unavailable"=>(None,Some("Currency conversion unavailable")),
                    Err(_)=>(None,None),
                };
                Ok::<_,crate::figures::FiguresError>((reader.demands(),reader.fx_demands(),out,reason))
            });
            Ok(result.ok()) // allow-swallow: computation failure becomes a failed fill; only the safe reason above is retained
        }).await;
        let Ok(Some((demands,fx_demands,out,reason)))=pass else { return Err(None) };
        // Made under this key even when it read no market data (every bot on a venue the reader cannot read): ready
        // figures are current while the key is (`render`), and an unrecorded key would leave them never shown.
        if demands.is_empty() && fx_demands.is_empty(){ return out.ok_or(reason);}
        // Conversions from the market-data provider, never over the venue's wire (it carries the venue's key).
        if !fx_demands.is_empty() && crate::web::tracker::fx::fill(app,&identity,config,fx_demands).await.is_err() { return Err(None); }
        if !demands.is_empty() { cache.fill_bounded(wire,demands,now.utc().timestamp(),&app.figure_service.compute()).await; }
    }
    Err(None)
}
pub async fn prepare(app:&App,user:i64)->Result<Snapshot,WebError>{
    begin(app,user).await
}

/// Attempts at a settings metrics panel; the last is published whatever was written while it was computed.
const PANEL_ATTEMPTS:usize=3;
/// DcaMultiAsset#broadcast_metrics_panel after a settings commit, through the page figures' fill (`fill_result`): computed
/// on the builder's connection under the compute permit, never on the writer's, with the account's kept prices (warm
/// prices read no market). A write committed while it computes (the revision moved) recomputes it against the latest
/// rows, and the last attempt publishes whatever it read: as 2.x's after_update_commit always broadcasts, the page never
/// keeps the panel of rows that are gone. No chart or other bot is published.
/// `metrics`: false when the save moved only the rebalance rule, which owes the page its drift readout alone.
pub(crate) fn broadcast_metrics_panel(ctx:&crate::web::layout::Ctx,id:i64,stream:String,metrics:bool)->Result<(),WebError> {
    let user=ctx.user().ok_or_else(||WebError::Config("metrics broadcast has no owner".into()))?.id;
    let now=At::from_utc(ctx.now).ok_or_else(||WebError::Config("metrics time out of range".into()))?;
    let handle=tokio::runtime::Handle::try_current().map_err(|e|WebError::Task(e.to_string()))?;
    let (app,locale,prefix)=(ctx.app.clone(),ctx.locale,ctx.path(""));
    let pending=app.figure_service.panel_started();
    handle.spawn(async move {
        let _pending=pending;
        let mut kept:Option<(String,Cache)>=None;
        for attempt in 1..=PANEL_ATTEMPTS {
            let inner=app.clone();
            let info=match app.db(move|c|read_info(c,&inner,user)).await {
                Ok(info)=>info,
                Err(error)=>return crate::engine::log(&format!("[web] settings metrics panel could not be read: {error:?}")),
            };
            // The prices already fetched stay with the panel while the account's key is the same.
            if kept.as_ref().is_none_or(|(identity,_)|*identity!=info.identity) {
                let stale=app.figure_service.stale(user,&info.identity,now.utc().timestamp()).map(|(cache,_,_)|cache).unwrap_or_default();
                kept=Some((info.identity.clone(),stale));
            }
            let Some((_,cache))=kept.as_mut() else { return };
            cache.produced_by(info.producer.clone());
            let cipher=app.cipher.clone();
            let base=app.venue_key_url(crate::venue::ibkr::IBKR);
            let (venues,ibkr)=app.db(move|c|Ok((venue_egresses(c,&cipher),ibkr_wire(c,&cipher,user,base)))).await.unwrap_or_default();
            let mut wire=Wire::of(info.credentials.as_ref(),app.figure_source.clone()).with_venues(venues).with_ibkr(ibkr).settled_under(app.figure_service.compute());
            if let Some(version)=info.producer.alpaca() { wire=wire.with_origin(version.clone()); }
            let prefix=prefix.clone();
            let filled=tokio::time::timeout(app.figure_service.fill_timeout(),fill_result(&app,user,cache,&wire,now,|_,_|Ok(true),move|c,reader|
                super::settings_panels(c,id,reader,now,locale,&prefix))).await;
            let (html,readout)=match filled {
                Ok(Ok(panels))=>panels,
                Ok(Err(_))=>return crate::engine::log("[web] settings metrics panel could not be priced"),
                Err(_)=>return crate::engine::log("[web] settings metrics panel price read timed out"),
            };
            let (inner,stream,last)=(app.clone(),stream.clone(),attempt==PANEL_ATTEMPTS);
            let published=app.db(move|c| {
                let current=read_info(c,&inner,user)?;
                let held=current.revision==info.revision && info.producer.same(&current.producer);
                if held || last {
                    if metrics { inner.hub.broadcast(&stream,&crate::web::turbo::stream("replace","metrics",&html)); }
                    // D-REB-DRIFT-LATE: the drift readout the save's answer could not read from kept figures.
                    if let Some(readout)=&readout { inner.hub.broadcast(&stream,&crate::web::turbo::stream("replace","settings-rebalance-info",readout)); }
                }
                Ok(held || last)
            }).await;
            match published {
                Ok(true)=>return,
                Ok(false)=>{},
                Err(error)=>return crate::engine::log(&format!("[web] settings metrics panel delivery failed: {error:?}")),
            }
        }
    });
    Ok(())
}

/// The rebalance drift the account's last kept figures read for `bot`, as 2.x's settings answer reads its cached
/// metrics_with_current_prices (`Some(None)`: they read none), or None while none are kept in this locale and paths.
pub(crate) fn kept_drift(c:&Connection,app:&App,user:i64,bot:i64,locale:&str,prefix:&str)->Option<Option<crate::v2::BigDec>> {
    if matches!(app.figure_source,Source::Disabled) { return None; }
    let info=read_info(c,app,user).ok()?;
    let (cache,_,revision)=app.figure_service.stale(user,&info.identity,app.now().timestamp())?;
    let kept=cache.kept(&kept_key(revision,cache.stamp()?,locale,prefix))?;
    // [the drift or null, what it was measured on]: kept for another composition, venue or lock, it is no drift of this bot.
    let kept=kept["figures"]["bots"][bot.to_string()].get("rebalance_drift")?;
    if kept[1].as_str()!=Some(super::rebalance_inputs(c,bot).ok()?.as_str()) { return None; }
    match &kept[0] {
        Value::String(drift)=>crate::v2::BigDec::parse(drift).ok().map(Some),
        _=>Some(None),
    }
}
/// Boxed, so that its type is known: the end of a fill publishes, and publishing begins a fill.
type Begun<'a>=std::pin::Pin<Box<dyn std::future::Future<Output=Result<Snapshot,WebError>>+Send+'a>>;
fn begin(app:&App,user:i64)->Begun<'_>{ Box::pin(async move {
    if matches!(app.figure_source,Source::Disabled){return Ok(Snapshot::Cold);}
    let inner=app.clone();
    let info=app.db(move|c|read_info(c,&inner,user)).await?;
    let Some(now)=At::from_utc(app.now()) else{return Ok(Snapshot::Failed(None))};
    // While the current revision's figures are being made, or wait for a fill, the last ready ones are shown.
    let stale=|app:&App|app.figure_service.stale(user,&info.identity,now.utc().timestamp())
        .map_or(Snapshot::Cold,|(cache,until,revision)|{let at=cache.stamp().unwrap_or(now);Snapshot::Stale(cache.with_fx(app.fx_cache.store.clone()),at,revision,until)});
    match app.figure_service.begin(user,&info.identity,info.revision,now.utc().timestamp()) {
        Load::Cold=>Ok(stale(app)),Load::Failed(reason)=>Ok(Snapshot::Failed(reason)),
        // Other accounts hold both fills: the demand is kept, and the end of one of theirs serves it.
        Load::Busy=>{app.figure_service.want(user);Ok(stale(app))},
        Load::Ready(cache,_,until)=>{let at=cache.stamp().unwrap_or(now);Ok(Snapshot::Ready(cache.with_fx(app.fx_cache.store.clone()),at,info.revision,Some(info.mark),until))},
        Load::Start(ticket,cache)=>{ let shown=stale(app); spawn_fill(app,user,info,now,ticket,cache.with_fx(app.fx_cache.store.clone()),None); Ok(shown) }
    }
})}
/// A fill of this account's market cache, on a task of its own. `work`: what the queue asked of it (`follow`).
fn spawn_fill(app:&App,user:i64,info:Info,now:At,ticket:super::service::Ticket,mut cache:Cache,work:Option<Work>) {
    let inner=app.clone();let source=app.figure_source.clone();
    tokio::spawn(async move {
        let keys=work.as_ref().map(|work|work.locales.clone()).unwrap_or_default();
        // Past its deadline the fill stops waiting; a worker it started finishes on its own, holding the compute permit.
        let timed=tokio::time::timeout(inner.figure_service.fill_timeout(),async {
            // The venues' egresses are a settings read, inside the deadline and outside the compute permit.
            let (venues,ibkr)={ let (cipher,base)=(inner.cipher.clone(),inner.venue_key_url(crate::venue::ibkr::IBKR)); inner.db(move|c|Ok((venue_egresses(c,&cipher),ibkr_wire(c,&cipher,user,base)))).await.unwrap_or_default() };
            let mut wire=Wire::of(info.credentials.as_ref(),source).with_venues(venues).with_ibkr(ibkr).settled_under(inner.figure_service.compute());
            if let Some(version)=info.producer.alpaca() { wire=wire.with_origin(version.clone()); }
            cache.produced_by(info.producer.clone());
            // What the figures show besides their numbers, read before them: stale figures are held to it (`stale_shown`).
            // On the builder's connection, as the fill's other reads: never the one pages use.
            let shape=build(&inner,move|c|Ok(shape(c,user)?)).await.unwrap_or(Value::Null); // allow-swallow: no shape, and the figures are never shown stale
            (shape,fill(&inner,user,&mut cache,&wire,now,keys).await)
        }).await;
        let timed_out=timed.is_err();
        let (shape,result)=timed.unwrap_or((Value::Null,Err(None)));
        let check=inner.clone();
        let current=inner.db(move|c|read_info(c,&check,user)).await;
        // Made under the producer the account still has: a key added, replaced or removed meanwhile is another one.
        let credentials=matches!(current,Ok(ref current) if info.producer.same(&current.producer));
        let unchanged=credentials && matches!(current,Ok(ref current) if current.revision==info.revision);
        cache.set_stamp(now);
        // A bot left without figures after a transient price read (`figure::computed`'s `raised`): these figures last only
        // the price's minute, so the next read fills again and asks the quote afresh, as 2.x retries its metrics job.
        let retry=matches!(&result,Ok(rendered) if rendered.iter().any(|(_,(figures,_,_),_)|figures["raised"].is_array() || figures["retry"]==true));
        // Figures that read the bot sales last no longer than those sales (D-SELL-ONLY-*).
        let sales_until=result.as_ref().ok().and_then(|rendered|rendered.iter().filter_map(|(_,(_,_,sales),_)|match sales { Some(Sales::Warm{expires,..})=>Some(expires.timestamp()), _=>None }).min());
        let retry_at=now.utc().timestamp().saturating_add(crate::figures::page_market::PRICE_TTL);
        let (ready,reason,deadline)=match result {
            // What the last pass rendered is kept with the cache: no page computes it. Kept too when a write overtook the
            // fill, for the revision it read: shown as stale (`Snapshot::Stale`) while the next fill runs, never as
            // current (`Service::begin` serves ready figures of the current revision only), so a stream of writes cannot
            // keep every fill from ending in figures.
            Ok(rendered) if credentials=>match build(&inner,move|c|lock_deadline(c,user,now)).await {
                Ok(deadline)=>{
                    for ((locale,prefix),rendered,deps) in rendered { cache.keep(kept_key(info.revision,now,&locale,&prefix),kept_value(rendered,&deps)); }
                    cache.keep(shape_key(info.revision),std::sync::Arc::new(shape));
                    let deadline=[deadline,sales_until].into_iter().flatten().min();
                    (true,None,if retry { Some(deadline.map_or(retry_at,|deadline:i64|deadline.min(retry_at))) } else { deadline })
                }
                Err(_)=>(false,None,None), // a lifetime that cannot be read is no lifetime: the next read fills again
            },
            Err(Some(reason)) if unchanged=>(false,Some(reason),None),
            // Stored at once: no CPU work (which would wait for the worker still running) before the failure is known.
            Err(None) if timed_out=>(false,None,None),
            _=>(false,build(&inner,move|c|Ok(walk_reason(c,user))).await.unwrap_or(None),None), // allow-swallow: an unread reason shows the plain no value
        };
        ticket.finish_until(cache,ready,reason,inner.now().timestamp(),deadline);
        // Whoever waits and has no fill running hears the end of this one: this account, or one the two-fill
        // limit turned away. A fill a write overtook is not published: publishing starts the next fill, and each
        // fill a waiting account starts spends one of its own allowance (`service::ALLOWANCE`), so failures and
        // writes end in a publication, not a loop. Waiting behind another account spends nothing.
        // ponytail: every waiting account per fill end; one queue of accounts if installs grow past a handful.
        // A publication that fails here (a transient database error) is handed to the `figures` service, which tries
        // it again with its backoff (`follow`).
        let mut publish:std::collections::BTreeSet<i64>=inner.figure_service.waiting_idle().into_iter().collect();
        match work {
            // A write overtook this fill: its work goes back on the queue, which starts the next fill with it.
            Some(work) if !unchanged=>inner.figure_service.enqueue(user,Work{not_before:inner.now().timestamp(),..work}),
            Some(work) if work.publish=>{ publish.insert(user); }
            _=>{}
        }
        for waiting in publish {
            if publish_with(inner.clone(),waiting).await.is_err() { inner.figure_service.mark_owner(waiting); }
        }

    });
}
/// Kept figures with the request's form token written where the renderer left each form's empty token
/// (`figure::kept_account`), and nowhere else: stored text is never searched.
fn with_token(figures:&Value,slots:&super::Slots,csrf:&str)->Value {
    let mut out=figures.clone();
    for (bot,offsets) in slots {
        if let Some(Value::String(metrics))=out.get_mut("bots").and_then(|bots|bots.get_mut(bot)).and_then(|bot|bot.get_mut("metrics")) {
            *metrics=super::holdings::with_token(metrics,offsets,csrf);
        }
    }
    out
}
/// Converts a terminal computation failure into absence at every dependent presentation target.
/// `Ok(None)` while the figures are cold; an error only when the fallback cannot read the account's bots.
pub fn render(c:&Connection,user:i64,snapshot:&Snapshot,locale:&str,csrf:&str,prefix:&str,clock:&dyn crate::engine::Clock)->Result<Option<Value>,WebError>{
    let shown=render_kept(c,user,snapshot,locale,csrf,prefix,clock)?;
    // The account's currency, applied as they are shown (`figure::denominate`): kept figures carry their amounts in USD.
    let store=match snapshot { Snapshot::Ready(cache,..)|Snapshot::Stale(cache,..)=>cache.fx_store().cloned(), _=>None };
    let Some(shown)=shown else { return Ok(None) };
    // Formatting, not figure work: its own budget, so a page's read of kept figures stays free of figure steps.
    budget::apart(||{
        let den=match store { Some(store)=>crate::web::tracker::fx::shown_now(&store,c,user,clock.now().timestamp())?,
                              None=>crate::figures::totals::Denomination{currency:"USD".into(),rate:crate::figures::dec::Dec::one()} };
        super::denominate_value(&shown,&den).map(Some).map_err(|e|WebError::Task(format!("figure currency: {e:?}")))
    })
}
fn render_kept(c:&Connection,user:i64,snapshot:&Snapshot,locale:&str,csrf:&str,prefix:&str,clock:&dyn crate::engine::Clock)->Result<Option<Value>,WebError>{
    match snapshot {
        Snapshot::Cold=>return Ok(None),
        // Whatever the failure, its figures are absent; the reason is the queue's, not the page's.
        Snapshot::Failed(_)=>{}
        Snapshot::Ready(cache,now,prepared_revision,read,until)=>{
            let current=cache.producer().as_ref().is_some_and(|producer|producer.is_current(c).unwrap_or(false));
            // The fingerprint is the most expensive read of a warm page, and `prepare` read it a moment ago on this
            // connection (App::db's one): read again only if anything was written since.
            let unchanged=read.is_some_and(|read|mark(c).ok()==Some(read));
            if current && (unchanged || revision(c,user,clock.now()).ok().map(|(revision,_)|revision)==Some(*prepared_revision)) {
                // The figures are a function of this cache, the revision and `now` (the cache's stamp), and of how they
                // are rendered. The fill or the queue renders them; a page only reads what was kept, and a form token is
                // per request: kept figures record where each form's field goes, and a page writes its own.
                let Some(kept)=cache.kept(&kept_key(*prepared_revision,*now,locale,prefix)) else { return Ok(None) };
                // Rendered with conversions that no longer hold (refreshed, expired, another provider): the loading state,
                // and the queue renders them anew.
                if !fx_holds(c,cache,&kept_fx(&kept),clock.now().timestamp()) { return Ok(None); }
                // Rendered from bot sales that are not the ones read now: the loading state, and the queue renders them anew.
                if !sales_hold(c,user,&kept,clock.now()) { return Ok(None); }
                let Ok(slots)=serde_json::from_value::<super::Slots>(kept["slots"].clone()) else { return Ok(None) };
                let shown=with_token(&kept["figures"],&slots,csrf);
                // Their lifetime is checked as they are shown, not when the page prepared them: past the cut (or a wash-sale
                // lock's end) the page shows the loading state and the queue fills again.
                if clock.now().timestamp()>=*until { return Ok(None); }
                return Ok(Some(shown));
            }
        }
        Snapshot::Stale(cache,at,revision,until)=>{
            let current=cache.producer().as_ref().is_some_and(|producer|producer.is_current(c).unwrap_or(false));
            if !current || clock.now().timestamp()>=*until { return Ok(None); }
            let (Some(kept),Some(then))=(cache.kept(&kept_key(*revision,*at,locale,prefix)),cache.kept(&shape_key(*revision))) else { return Ok(None) };
            if !fx_holds(c,cache,&kept_fx(&kept),clock.now().timestamp()) || !sales_hold(c,user,&kept,clock.now()) { return Ok(None); }
            let Ok(slots)=serde_json::from_value::<super::Slots>(kept["slots"].clone()) else { return Ok(None) };
            return Ok(stale_shown(with_token(&kept["figures"],&slots,csrf),&then,&shape(c,user)?));
        }
    }
    // Figures that cannot be had are absent: no widget, no dash, no message, only the targets a later publication
    // replaces (the chart in its not-charted form).
    let absent=|id:&str| if id=="chart" { super::plot::NOT_CHARTED.to_string() } else { format!("<div id=\"{id}\"></div>") };
    // The fallback is every bot's empty targets, or nothing: a failure to read the bots fails the render, never publishes the
    // headline alone. Read as `db::account_bots` reads them, outside any figure's budget.
    let mut bots=serde_json::Map::new();
    let mut statement=c.prepare("SELECT id, type FROM bots WHERE user_id = ?1 AND status != ?2")?;
    for row in statement.query_map(rusqlite::params![user,crate::enums::BotStatus::Deleted as i64],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?)))? {
        let (id,kind)=row?;
        let (_,kind)=super::kind_of(kind.as_deref());
        let mut absent=serde_json::json!({"tile":absent(&format!("pnl_bots_{kind}_{id}")),"metrics":absent("metrics"),"chart":absent("chart")});
        // A rule that is on keeps its note, and no drift the failure no longer reads.
        if let Some(note)=super::rebalance_note(c,id,locale).map_err(|e|WebError::Task(format!("{e:?}")))? { absent["rebalance_info"]=Value::String(note); }
        bots.insert(id.to_string(),absent);
    }
    Ok(Some(serde_json::json!({"bots":bots,"account":absent(super::Scope::All.target()),"scopes":super::Scope::all_absent()})))
}
/// What a page shows: the kept figures, or None (2.x's loading state) while they are not kept, and then the queue makes
/// and publishes them in the page's locale and paths.
pub fn render_page(app:&App,c:&Connection,user:i64,snapshot:&Snapshot,locale:&str,csrf:&str,prefix:&str)->Result<Option<Value>,WebError>{
    let shown=render(c,user,snapshot,locale,csrf,prefix,&*app.clock)?;
    if (shown.is_none() || matches!(snapshot,Snapshot::Stale(..))) && !matches!(app.figure_source,Source::Disabled) { enqueue_page(app,user,locale,prefix); }
    Ok(shown)
}
/// Puts the user's figures on their streams (`figure::streams`): every tile, each bot page's metrics and chart, and the
/// account headline. Each is rendered as 2.x renders a broadcast: in the user's locale and under its paths
/// (Bot#with_user_locale, ApplicationController#default_url_options), with no token in a form (the renderer has no
/// session). 2.x broadcasts what was asked for; one publication carries every target, each payload 2.x's own.
/// While a fill is in flight nothing is published: the user is noted as waiting, and the fill's end publishes.
pub async fn publish(app:&App,user:i64)->Result<(),WebError>{
    publish_with(app.clone(),user).await.map(|_|())
}
/// `true` once a publication went out; `false` when the account was left waiting (a fill runs, or the figures were
/// overtaken), for the end of a fill, or the caller, to publish.
/// A refresh of the offered display currencies' rates is running (`follow`).
static OFFERED_RUNNING:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
/// When the loop next looks at the offered rates: held for hours and renewed in their last hour, so once a minute is
/// plenty (a switch asks for its own rate when it is not held).
static OFFERED_NEXT:std::sync::atomic::AtomicI64=std::sync::atomic::AtomicI64::new(0);
const OFFERED_EVERY:i64=60;
async fn publish_with(app:App,user:i64)->Result<bool,WebError>{
    // Ready figures are held against the account as it is once rendered, just before delivery: a publication whose
    // figures expired, were written or were refilled meanwhile delivers nothing, and is tried once more, which finds them
    // ready anew or starts a fill whose end publishes.
    for _ in 0..2 {
        let snapshot=begin(&app,user).await?;
        // Stale figures are never published: the fill for the current revision publishes as it ends.
        if matches!(snapshot,Snapshot::Cold|Snapshot::Stale(..)){app.figure_service.want(user);return Ok(false);}
        let serial=app.figure_service.settled(user);
        let ready=matches!(snapshot,Snapshot::Ready(..));
        let inner=app.clone();
        let (streams,info,unkept,expired,fx,provider)=app.db(move|c|{
            let key=own_key(c,user)?;
            let expired=matches!(&snapshot,Snapshot::Ready(..,until) if inner.now().timestamp()>=*until);
            // The conversions the figures published read: a replay holds only while they do (`resubscribed`).
            let mut fx=match &snapshot { Snapshot::Ready(cache,at,revision,..)=>cache.kept(&kept_key(*revision,*at,&key.0,&key.1)).map(|kept|kept_fx(&kept)).unwrap_or_default(), _=>FxDeps::default() };
            // The published HTML is in the account's currency (`render`): it holds only while that rate does, though the
            // kept figures do not read it.
            display_rate(c,&inner,user,&mut fx)?;
            fx.shown=Some(shown_currency(c,&inner,user)?);
            let (streams,unkept)=match render(c,user,&snapshot,&key.0,"",&key.1,&*inner.clock)? {
                // A failure here fails the publication: nothing is recorded or delivered, and the caller's retry keeps the demand.
                Some(rendered)=>(super::streams(c,user,&rendered).map_err(|e|WebError::Task(format!("figure streams: {e:?}")))?,None),
                None=>(vec![],(ready&&!expired).then_some(key)),
            };
            let info=if ready { Some(read_info(c,&inner,user)?) } else { None };
            // The provider the conversions are checked against as the publication is accepted.
            let provider=if fx.pairs.is_empty() { String::new() } else { crate::web::tracker::fx::provider(c).map(|(identity,_)|identity).unwrap_or_default() };
            Ok((streams,info,unkept,expired,fx,provider))
        }).await?;
        // Expired while it was being rendered: tried once more, which fills anew.
        if expired { continue; }
        // Ready, and nothing kept in the account's own key: the queue renders it from this cache and publishes.
        if let Some(key)=unkept { app.figure_service.enqueue(user,Work{publish:true,locales:[key].into(),not_before:app.now().timestamp()}); return Ok(false); }
        if ready {
            // A conversion refreshed or expired since the render refuses the publication, as a write does.
            let store=app.fx_cache.store.clone();let clock=app.clock.clone();
            let holds=move|fx:&FxDeps|fx.pairs.is_empty() || store.current(fx,&provider,clock.now().timestamp());
            let fresh=info.is_some_and(|info|app.figure_service.record_with(user,serial,&info.identity,info.revision,app.now().timestamp(),&streams,fx,holds));
            if !fresh { continue; }
        }
        app.figure_service.served(user);
        deliver(&app,streams).await;
        return Ok(true);
    }
    // Overtaken twice: the account waits, and the end of the next fill publishes.
    app.figure_service.want(user);
    Ok(false)
}

/// The currency the account's figures are drawn in now (`render`): its display currency while that rate holds, else USD.
fn shown_currency(c:&Connection,app:&App,user:i64)->Result<String,WebError>{
    Ok(crate::web::tracker::fx::shown_now(&app.fx_cache.store,c,user,app.now().timestamp())?.currency)
}
/// How long a fill waits for its account's display rate before it renders (in dollars, without one).
const DISPLAY_RATE_WAIT:Duration=Duration::from_secs(3);
/// Adds the display currency's held rate, as it stands now, to what a publication's HTML depends on. Dollars, or no held
/// rate (the HTML is in dollars then), add nothing.
fn display_rate(c:&Connection,app:&App,user:i64,fx:&mut FxDeps)->Result<(),WebError>{
    let currency:String=c.query_row("SELECT display_currency FROM users WHERE id=?1",[user],|r|r.get(0))?;
    let currency=crate::figures::totals::normalized_currency(&currency);
    if currency=="USD" { return Ok(()); }
    let Ok((identity,Some(_)))=crate::web::tracker::fx::provider(c) else { return Ok(()) };
    let Some(held)=app.fx_cache.store.get(&identity,"USD",&currency,app.now().timestamp()) else { return Ok(()) };
    if fx.pairs.is_empty() { fx.identity=identity.clone(); }
    if fx.identity==identity { fx.pairs.insert(format!("USD->{currency}"),held.generation); }
    Ok(())
}
/// Puts payloads on the hub. Each connection's mailbox keeps the latest payload of every target (`cable::Mailbox`), so
/// a large account's publication neither waits on a slow connection nor pushes a healthy one off.
pub async fn deliver(app:&App,streams:Vec<(String,String)>){
    for (stream,html) in streams { app.hub.broadcast(&stream,&html); }
}

/// What a connection that (re)subscribes to one of `user`'s figure streams is sent: the account's latest publication on
/// it while its figures are fresh (`Service::latest`). Otherwise nothing, and one publication is asked for, as a page
/// asks (`publish`): ready figures go out at once, and otherwise the account waits, through the fill and allowance
/// machinery, and the fill's end publishes. So a page that stays mounted converges after any reconnect: after a
/// dropped publication, after its figures expired or were written, after the account was evicted, after a restart.
/// An account with no figures (no Alpaca key, or market data disabled) is sent and asks nothing.
/// The account's latest publication on `stream` while its figures are fresh (`Service::latest`), asking nothing.
pub async fn latest(app:&App,user:i64,stream:&str)->Option<Vec<std::sync::Arc<str>>>{
    let inner=app.clone();
    let info=app.db(move|c|read_info(c,&inner,user)).await.ok()?;
    app.figure_service.latest(user,&info.identity,info.revision,app.now().timestamp(),stream)
}
/// A page in `locale` under `prefix` found no figures to show: they are made and published by the queue.
pub fn enqueue_page(app:&App,user:i64,locale:&str,prefix:&str) {
    app.figure_service.enqueue(user,Work{publish:true,locales:[(locale.to_string(),prefix.to_string())].into(),not_before:app.now().timestamp()});
}
/// One account's queued work (`follow`). A ready entry renders the keys it lacks from its own cache, with no market
/// request; otherwise a fill starts and carries the work, or the work waits for the fill that runs (`Service::enqueue`
/// parks it) or for capacity.
async fn consume(app:&App,user:i64,mut work:Work) {
    if matches!(app.figure_source,Source::Disabled){return;}
    let inner=app.clone();
    let info=match app.db(move|c|read_info(c,&inner,user)).await {
        Ok(info)=>info,
        Err(_)=>{ work.not_before=app.now().timestamp().saturating_add(1); app.figure_service.enqueue(user,work); return; }
    };
    let Some(now)=At::from_utc(app.now()) else{return};
    match app.figure_service.begin(user,&info.identity,info.revision,now.utc().timestamp()) {
        Load::Ready(cache,_,_)=>{
            let cache=cache.with_fx(app.fx_cache.store.clone());
            let at=cache.stamp().unwrap_or(now);
            let (publish,mut keys,revision)=(work.publish,work.locales.clone(),info.revision);
            let Ok((identity,config))=app.db(crate::web::tracker::fx::provider).await else { work.not_before=now.utc().timestamp().saturating_add(1); app.figure_service.enqueue(user,work); return; };
            let clock=app.now().timestamp();
            let fx=app.fx_cache.store.snapshot(&identity,clock);
            let held=identity.clone();
            match build(app,move|c|{ if publish { keys.insert(own_key(c,user)?); } Ok(keep(c,user,&cache,at,revision,&keys,&fx,&held,clock)) }).await {
                // A conversion was not held: fetched from the provider, and the work comes back to render with it (a
                // failure is held too, so the next pass finds an answer).
                Ok(Kept::Fx(pairs))=>{
                    if crate::web::tracker::fx::fill(app,&identity,config,pairs).await.is_err() { work.not_before=now.utc().timestamp().saturating_add(1); }
                    app.figure_service.enqueue(user,work);
                }
                // Published only once its own key is kept: a publication never computes.
                Ok(Kept::Done)=>if publish && publish_with(app.clone(),user).await.is_err() { app.figure_service.mark_owner(user); },
                // A write overtook the pass: the work is queued again. Its retry finds the new revision and starts a fill
                // that carries it, and a fill a write overtakes queues it again too (`spawn_fill`): the work ends in a fill
                // that no write overtook.
                Ok(Kept::Overtaken)=>{ work.not_before=now.utc().timestamp(); app.figure_service.enqueue(user,work); }
                // Nothing moved, so a retry would compute the same: said once, and left to the next fill (a write, the cut).
                // A publication it owed waits for that fill, whose end publishes for every waiting account.
                Ok(Kept::Failed(why))=>{
                    app.figure_service.note(&format!("figures: account {user}: keys not rendered from its ready figures: {why}"));
                    if publish { app.figure_service.want(user); }
                },
                // The builder could not run: tried again a second on.
                Err(_)=>{ work.not_before=now.utc().timestamp().saturating_add(1); app.figure_service.enqueue(user,work); }
            }
        }
        Load::Start(ticket,cache)=>spawn_fill(app,user,info,now,ticket,cache.with_fx(app.fx_cache.store.clone()),Some(work)),
        Load::Cold=>app.figure_service.enqueue(user,work),
        Load::Busy=>{ work.not_before=now.utc().timestamp().saturating_add(1); app.figure_service.enqueue(user,work); }
        Load::Failed(_)=>if work.publish && publish_with(app.clone(),user).await.is_err() { app.figure_service.mark_owner(user); },
    }
}
pub async fn resubscribed(app:&App,user:i64,stream:&str)->Vec<std::sync::Arc<str>>{
    if matches!(app.figure_source,Source::Disabled){return Vec::new();}
    let inner=app.clone();
    // A failure to read the account (a transient database error) asks for the publication through the retry path.
    let info=match app.db(move|c|read_info(c,&inner,user)).await { Ok(info)=>info, Err(_)=>{ app.figure_service.mark_owner(user); return Vec::new(); } };
    if let Some((kept,fx))=app.figure_service.latest_with(user,&info.identity,info.revision,app.now().timestamp(),stream) {
        // Rendered with conversions that no longer hold (a tracker request refreshed the display rate, one expired, the
        // provider changed): not replayed; a publication is asked for instead.
        let store=app.fx_cache.store.clone();let now=app.now().timestamp();
        // Drawn in a currency the account is no longer shown in (switched since, or a rate held since): not replayed.
        let inner=app.clone();
        let holds=app.db(move|c|Ok(fx.shown==Some(shown_currency(c,&inner,user)?)
            && (fx.pairs.is_empty() || crate::web::tracker::fx::provider(c).is_ok_and(|(identity,_)|store.current(&fx,&identity,now))))).await.unwrap_or(false);
        if holds { return kept; }
    }
    let app=app.clone();
    tokio::spawn(async move { if publish_with(app.clone(),user).await.is_err() { app.figure_service.mark_owner(user); } });
    Vec::new()
}

/// How long the `figures` service gathers marks before it publishes: a basket's legs and a sweep's fills come together.
const COALESCE:Duration=Duration::from_millis(500);
/// The longest the `figures` service sleeps before it looks at the queue's clock again.
const QUEUE_POLL:Duration=Duration::from_secs(1);
/// A publication that failed (a transient database error) is tried again after `BACKOFF`, doubling, at most `RETRIES`
/// times in a row: about eight seconds in all.
const BACKOFF:Duration=Duration::from_millis(250);
const RETRIES:u32=5;
/// The `figures` service of `deltabadger serve`: an order the engine recorded or wrote changes its bot's figures, and
/// 2.x then broadcasts them (Bot::UpdateMetricsJob). Two parts in one future. One reads the engine's queue as fast as
/// it fills and only marks the bot (`Service::mark`: O(1), one mark per bot, never waiting), so nothing accumulates
/// there while a publication runs. The other wakes on a mark, gathers the burst for `COALESCE`, and publishes each
/// owner once. A write moved the revision, so a publication starts a fill and its end publishes. Returns once a stop is
/// requested; an engine that went away leaves it waiting for that stop.
pub async fn follow(app:App,mut events:tokio::sync::mpsc::UnboundedReceiver<crate::engine::events::EngineEvent>,mut stop:tokio::sync::watch::Receiver<bool>)->Result<(),String>{
    use crate::engine::events::EngineEvent;
    let service=app.figure_service.clone();
    let marking=async {
        while let Some(event)=events.recv().await {
            if let EngineEvent::OrderRecorded{bot_id,..}|EngineEvent::OrderUpdated{bot_id,..}=event { service.mark(bot_id); }
        }
    };
    let publishing=async {
        let mut failures=0u32;
        let mut tick=super::warm::next_tick(app.now().timestamp());
        loop {
            if app.now().timestamp()>=tick { super::warm::tick(&app).await; tick=super::warm::next_tick(app.now().timestamp()); }
            // Woken by a mark, by queued work, or by the earliest queued work falling due.
            // ponytail: the clock is looked at once a second while nothing else wakes this; a clock-change signal if that matters.
            let due=service.next_due().map_or(tick,|due|due.min(tick));
            let wait=Duration::from_secs(due.saturating_sub(app.now().timestamp()).max(0) as u64).min(QUEUE_POLL);
            if !wait.is_zero() { tokio::select!{ _=service.marked_wait()=>{}, _=tokio::time::sleep(wait)=>{} } }
            for (user,work) in service.take_due(app.now().timestamp()) { consume(&app,user,work).await; }
            // Conversions a page wanted (the tracker's display currency): filled for the install, outside any request and
            // past any account's key. A failed fill is held as a failure (`fx::FAILURE_TTL`); the next page asks again.
            let wanted=service.take_fx();
            if !wanted.is_empty() {
                if let Ok((identity,config))=app.db(crate::web::tracker::fx::provider).await { let _=crate::web::tracker::fx::fill(&app,&identity,config,wanted).await; } // allow-swallow: a failure is held for the page, and a page that finds none wants it again
            }
            // The offered display currencies' rates, held before anyone switches to one (fx::keep_offered).
            // Beside the loop, one at a time: it reads the database and may wait on the provider, and marks and publications
            // must not wait behind it.
            let now=app.now().timestamp();
            if now>=OFFERED_NEXT.load(std::sync::atomic::Ordering::Acquire) && !OFFERED_RUNNING.swap(true,std::sync::atomic::Ordering::AcqRel) {
                OFFERED_NEXT.store(now.saturating_add(OFFERED_EVERY),std::sync::atomic::Ordering::Release);
                let app=app.clone();
                tokio::spawn(async move {
                    let _=crate::web::tracker::fx::keep_offered(&app).await; // allow-swallow: a failure is held, and asked again on a later wake
                    OFFERED_RUNNING.store(false,std::sync::atomic::Ordering::Release);
                });
            }
            if service.marked()==0 && !service.has_owners() { continue; }
            tokio::time::sleep(COALESCE).await;
            let bots=service.take_marked();
            let mut owners=service.take_owners();
            if bots.is_empty() && owners.is_empty() { continue; }
            // A failed lookup or publication keeps its bots or its account marked: they are tried again after a backoff.
            let mut failed_bots=Vec::new();
            if !bots.is_empty() {
                let ids=serde_json::json!(bots).to_string();
                let found=app.db(move|c|{
                    let mut s=c.prepare("SELECT DISTINCT user_id FROM bots WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY user_id")?;
                    let users=s.query_map([ids],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
                    Ok(users)
                }).await;
                match found { Ok(users)=>owners.extend(users), Err(_)=>failed_bots.extend(bots) }
            }
            let mut failed_owners=Vec::new();
            for user in owners { if publish(&app,user).await.is_err() { failed_owners.push(user); } }
            if failed_bots.is_empty() && failed_owners.is_empty() { failures=0; continue; }
            failures+=1;
            // ponytail: RETRIES attempts, then the demand waits for the next order or page request, as 2.x's job would.
            if failures>RETRIES { failures=0; continue; }
            tokio::time::sleep(BACKOFF*2u32.pow(failures-1)).await;
            for bot in failed_bots { service.mark(bot); }
            for user in failed_owners { service.mark_owner(user); }
        }
    };
    let engine_gone=tokio::select!{
        _=stop.wait_for(|stopped|*stopped)=>false,
        _=marking=>true,
        _=publishing=>false,
    };
    if engine_gone { let _=stop.wait_for(|stopped|*stopped).await; } // allow-swallow: an error means no stop can come, and returning is the stop
    Ok(())
}

#[cfg(test)]
mod credential_cache_tests {
    use super::*;
    use crate::{web::Config,engine::FixedClock,venue::http::ScriptedTransport};
    #[tokio::test]
    async fn r_each_credential_column_starts_figures_with_an_empty_market_cache() {
        let dir=tempfile::tempdir().unwrap();let file=dir.path().join("primary.sqlite3");
        let c=Connection::open(&file).unwrap();c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
        c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('r@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();
        c.execute("INSERT INTO exchanges(type,name,created_at,updated_at)VALUES('Exchanges::Alpaca','Alpaca','2026-01-01','2026-01-01')",[]).unwrap();
        let now="2026-09-10T12:00:00Z".parse().unwrap();
        let env=|name:&str|(name=="SECRET_KEY_BASE").then(||"settings-cache-test-secret".to_string());
        let app=App::new(Config::from_env(&env).unwrap(),&env,Connection::open(&file).unwrap(),std::sync::Arc::new(FixedClock(now))).unwrap();
        c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,key,secret,passphrase,created_at,updated_at)VALUES(1,1,0,1,?1,?2,?3,'2026-01-01','2026-01-01')",(app.cipher.encrypt("a"),app.cipher.encrypt("a-secret"),app.cipher.encrypt("paper"))).unwrap();
        let columns=["key","secret","passphrase","access_token","rsa_signature_key","rsa_encryption_key","dh_param"];
        let request=HttpRequest{method:"GET",base:"https://data.alpaca.markets".into(),path:"/v2/stocks/quotes/latest".into(),query:vec![],body:None,not_after:None};
        let wire=ScriptedTransport::from_script(&serde_json::json!({"GET /v2/stocks/quotes/latest":[{"status":200,"body":{"quotes":{"AAA":{"ap":10000}}}}]}));
        for column in columns {
            let service=crate::web::figure::service::Service::default();
            let info=read_info(&c,&app,1).unwrap();
            let Load::Start(ticket,mut cache)=service.begin(1,&info.identity,info.revision,now.timestamp()) else{panic!("fresh source must start")};
            cache.fill(&wire,vec![request.clone()],now.timestamp()).await;assert!(cache.bytes()>0);ticket.finish(cache,true,now.timestamp());
            assert!(matches!(service.begin(1,&info.identity,info.revision,now.timestamp()),Load::Ready(..)),"R4 unchanged handle identity must reuse its ready cache");
            let replacement=if column=="passphrase"{"paper"}else{"b"};
            c.execute(&format!("UPDATE api_keys SET {column}=?1 WHERE id=1"),[app.cipher.encrypt(replacement)]).unwrap();
            let info=read_info(&c,&app,1).unwrap();
            let Load::Start(ticket,cache)=service.begin(1,&info.identity,info.revision,now.timestamp()) else{panic!("new digest must start")};
            assert_eq!(cache.bytes(),0,"R must discard A market entries when encrypted {column} changes");drop(ticket);
        }
    }
    #[tokio::test]
    async fn r_an_ibkr_key_replaced_mid_fill_is_another_producer_and_an_empty_market_cache() {
        // Rust-only (D-IBKR-FIGURES): the IBKR key's login reads IBKR's market data, so its version is part of the figures'
        // provenance as the Alpaca key's is, with an Alpaca key and without one.
        for alpaca in [false,true] {
            let dir=tempfile::tempdir().unwrap();let file=dir.path().join("primary.sqlite3");
            let c=Connection::open(&file).unwrap();c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
            c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('r@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();
            c.execute_batch("INSERT INTO exchanges(id,type,name,created_at,updated_at)VALUES(1,'Exchanges::Alpaca','Alpaca','2026-01-01','2026-01-01'),(2,'Exchanges::Ibkr','Interactive Brokers','2026-01-01','2026-01-01')").unwrap();
            let now:chrono::DateTime<chrono::Utc>="2026-09-10T12:00:00Z".parse().unwrap();
            let env=|name:&str|(name=="SECRET_KEY_BASE").then(||"settings-ibkr-cache-test-secret".to_string());
            let app=App::new(Config::from_env(&env).unwrap(),&env,Connection::open(&file).unwrap(),std::sync::Arc::new(FixedClock(now))).unwrap();
            if alpaca { c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,key,secret,passphrase,created_at,updated_at)VALUES(1,1,0,1,?1,?2,?3,'2026-01-01','2026-01-01')",(app.cipher.encrypt("a"),app.cipher.encrypt("a-secret"),app.cipher.encrypt("paper"))).unwrap(); }
            let no_ibkr=read_info(&c,&app,1).unwrap();
            c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,key,secret,access_token,created_at,updated_at)VALUES(1,2,0,1,?1,?2,?3,'2026-01-01','2026-01-01')",(app.cipher.encrypt("consumer"),app.cipher.encrypt("x"),app.cipher.encrypt("token-a"))).unwrap();
            let info=read_info(&c,&app,1).unwrap();
            assert!(!no_ibkr.producer.same(&info.producer) && !no_ibkr.producer.is_current(&c).unwrap(),"adding an IBKR key is another producer");
            assert!(!crate::engine::model::identity_current_for(&no_ibkr.identity,&info.identity).is_fresh());
            let service=crate::web::figure::service::Service::default();
            let Load::Start(ticket,mut cache)=service.begin(1,&info.identity,info.revision,now.timestamp()) else{panic!("fresh source must start")};
            cache.produced_by(info.producer.clone());
            let request=HttpRequest{method:"GET",base:"https://data.alpaca.markets".into(),path:"/v2/stocks/quotes/latest".into(),query:vec![],body:None,not_after:None};
            // The fill's wire carries the Alpaca key it reads with, as `spawn_fill`'s does.
            struct Keyed(ScriptedTransport,Option<crate::engine::model::CredentialVersion>);
            impl Transport for Keyed { fn producer(&self)->Option<crate::engine::model::CredentialVersion>{self.1.clone()} async fn send(&self,r:&HttpRequest)->Result<HttpResponse,TransportError>{self.0.send(r).await} }
            let wire=Keyed(ScriptedTransport::from_script(&serde_json::json!({"GET /v2/stocks/quotes/latest":[{"status":200,"body":{"quotes":{"AAA":{"ap":10000}}}}]})),info.producer.alpaca().cloned());
            cache.fill(&wire,vec![request],now.timestamp()).await;assert!(cache.bytes()>0);
            assert!(cache.producer().as_ref().unwrap().is_current(&c).unwrap());
            // The key is replaced while the fill runs: its end does not publish (`spawn_fill`'s check), its passes stop
            // (`fill_result`'s), and what it kept is not read back (`Reader::get`'s).
            c.execute("UPDATE api_keys SET access_token=?1 WHERE exchange_id=2",[app.cipher.encrypt("token-b")]).unwrap();
            let current=read_info(&c,&app,1).unwrap();
            assert!(!info.producer.same(&current.producer),"alpaca={alpaca}: the old fill does not publish");
            assert!(!cache.producer().as_ref().unwrap().is_current(&c).unwrap(),"alpaca={alpaca}: the old login's answers are not current");
            ticket.finish(cache,true,now.timestamp());
            assert!(service.stale(1,&current.identity,now.timestamp()).is_none(),"alpaca={alpaca}: the old login's figures are not shown");
            let Load::Start(ticket,cache)=service.begin(1,&current.identity,current.revision,now.timestamp()) else{panic!("a new IBKR key starts a new fill")};
            assert_eq!(cache.bytes(),0,"alpaca={alpaca}: the old login's market answers are not replayed");drop(ticket);
            assert!(current.producer.same(&read_info(&c,&app,1).unwrap().producer),"unchanged, the same producer");
        }
    }
    #[test]
    fn r_figure_auth_and_origin_are_captured_from_one_database_snapshot(){
        use rusqlite::hooks::{AuthAction,Authorization};
        use crate::{engine::FixedClock,web::Config};
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        let dir=tempfile::tempdir().unwrap();let file=dir.path().join("primary.sqlite3");
        let c=Connection::open(&file).unwrap();c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();c.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        c.execute("INSERT INTO users(email,encrypted_password,created_at,updated_at)VALUES('r@example.com','x','2026-01-01','2026-01-01')",[]).unwrap();
        c.execute("INSERT INTO exchanges(type,name,created_at,updated_at)VALUES('Exchanges::Alpaca','Alpaca','2026-01-01','2026-01-01')",[]).unwrap();
        let now="2026-09-10T12:00:00Z".parse().unwrap();let env=|name:&str|(name=="SECRET_KEY_BASE").then(||"settings-capture-test-secret".to_string());
        let app=App::new(Config::from_env(&env).unwrap(),&env,Connection::open(&file).unwrap(),Arc::new(FixedClock(now))).unwrap();
        c.execute("INSERT INTO api_keys(user_id,exchange_id,key_type,status,key,secret,passphrase,created_at,updated_at)VALUES(1,1,0,1,?1,?2,?3,'2026-01-01','2026-01-01')",(app.cipher.encrypt("a"),app.cipher.encrypt("a-secret"),app.cipher.encrypt("paper"))).unwrap();
        let before=read_info(&c,&app,1).unwrap().identity;
        let writer=Connection::open(&file).unwrap();let b=app.cipher.encrypt("b");let b_secret=app.cipher.encrypt("b-secret");let fired=Arc::new(AtomicBool::new(false));let signal=fired.clone();
        c.authorizer(Some(move|context:rusqlite::hooks::AuthContext<'_>|{
            if matches!(context.action,AuthAction::Read{table_name:"api_keys",column_name:"access_token"})&&!signal.swap(true,Ordering::SeqCst){
                writer.execute("UPDATE api_keys SET key=?1,secret=?2 WHERE id=1",(&b,&b_secret)).unwrap();
            }
            Authorization::Allow
        }));
        let captured=read_info(&c,&app,1).unwrap();assert!(fired.load(Ordering::SeqCst),"an encrypted replacement must actually commit between the auth and origin reads");
        assert_eq!(captured.credentials.as_ref().unwrap().key,"a","the auth read precedes the committed replacement");
        assert!(captured.identity==before,"A credentials must never be tagged with B cache provenance");
        assert_eq!(read_info(&c,&app,1).unwrap().credentials.unwrap().key,"b","the next read sees the replacement");
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::FixedClock,venue::http::ScriptedTransport};
    /// Each venue's public reads go through its own egress (ExchangeProxy.for by its name_id). One whose proxy is unusable
    /// is a settled failure for that venue, sent nowhere, never a direct connection; the other venues keep theirs.
    #[tokio::test]
    async fn a_venues_unusable_proxy_is_a_settled_failure_and_never_a_direct_read() {
        use crate::venue::http::{HttpRequest,Transport,TransportError};
        let c=rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
        let cipher=crate::crypto::Cipher::new(&crate::crypto::EncryptionKeys::resolve(&|_|None,"figures-egress-test-secret").unwrap());
        let now=chrono::Utc::now();
        crate::app_config::set(&c,&cipher,"proxy_binance","http://[unusable",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_binance_us","http://127.0.0.1:9",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_kraken","http://[unusable",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_mexc","http://[unusable",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_bingx","http://127.0.0.1:9",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_bitvavo","http://[unusable",now).unwrap();
        crate::app_config::set(&c,&cipher,"proxy_bybit","http://127.0.0.1:9",now).unwrap();
        let venues=super::venue_egresses(&c,&cipher);
        let of=|base:&str|venues.iter().find(|(b,_)|*b==base).map(|(_,t)|t.is_ok());
        assert_eq!((of(crate::venue::binance::URL),of(crate::venue::binance::US_URL),of(crate::venue::kucoin::URL),of(crate::venue::kraken::URL)),(Some(false),Some(true),Some(true),Some(false)));
        assert_eq!((of(crate::venue::mexc::URL),of(crate::venue::bitrue::URL),of(crate::venue::bingx::URL)),(Some(false),Some(true),Some(true)));
        assert_eq!((of(crate::venue::bitvavo::URL),of(crate::venue::bitget::URL),of(crate::venue::bybit::URL)),(Some(false),Some(true),Some(true)));
        assert_eq!(of(crate::venue::ibkr::URL),None,"IBKR has no public wire");
        let wire=super::Wire::of(None,super::Source::Live).with_venues(venues);
        let read=|base:&str|HttpRequest{method:"GET",base:base.into(),path:crate::venue::binance::TICKER_PRICE.into(),query:vec![],body:None,not_after:None};
        for base in [crate::venue::binance::URL,crate::venue::mexc::URL,crate::venue::bitvavo::URL] { assert!(matches!(wire.send_limited(&read(base),1024).await,Err(TransportError::Permanent(_))),"settled, and nothing sent"); }
        // A venue with no egress at all (its settings unreadable) is refused the same way, not read on the Alpaca wire.
        let bare=super::Wire::of(None,super::Source::Live);
        assert!(matches!(bare.send_limited(&read(crate::venue::binance::US_URL),1024).await,Err(TransportError::Permanent(_))));
        // IBKR (F1, Rust-only: D-IBKR-FIGURES): no public wire; without the account's login, or with one it cannot build, its
        // market data is settled, never sent elsewhere.
        let snapshot=HttpRequest{method:"GET",base:crate::venue::ibkr::URL.into(),path:crate::venue::ibkr::SNAPSHOT_PATH.into(),query:vec![("conids","265598".into())],body:None,not_after:None};
        assert!(matches!(bare.send_limited(&snapshot,1024).await,Err(TransportError::Permanent(_))));
        let broken=super::Wire::of(None,super::Source::Live).with_ibkr(Some(super::IbkrWire{user:1,base:String::new(),live:Err("the IBKR connection is incomplete".into()),reads:None}));
        assert!(matches!(broken.send_limited(&snapshot,1024).await,Err(TransportError::Permanent(_))));
        // No IBKR key: no login.
        assert!(super::ibkr_wire(&c,&cipher,1,String::new()).is_none());
    }

    /// The fingerprint runs on every page that shows figures. At the sizes of a real install (40,000 assets, four venues'
    /// listings, two years of orders, a ledger with splits), the assets and the listings of venues the account never
    /// traded on add no work to it: no scan of either table, by a category or anything else. Counted in SQLite VM
    /// steps, which do not depend on the machine.
    #[test]
    fn the_fingerprint_reads_no_whole_table_at_real_sizes() {
        use std::sync::{Arc,atomic::{AtomicU64,Ordering}};
        let c=rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
        let (t, v2) = ("'2024-01-01'", crate::sync::balance_store::V2_BALANCES);
        c.execute_batch(&format!("
            INSERT INTO users(id,email,encrypted_password,created_at,updated_at) VALUES (1,'o@example.com','x',{t},{t});
            INSERT INTO exchanges(id,type,name,created_at,updated_at) VALUES (1,'Exchanges::Alpaca','Alpaca',{t},{t}),(2,'Exchanges::Kraken','Kraken',{t},{t}),
                (3,'Exchanges::Binance','Binance',{t},{t}),(4,'Exchanges::Coinbase','Coinbase',{t},{t});
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) VALUES (1,'Fiat','usd','USD','US Dollar',{t},{t});
            -- The bots' venue at its real size: 7,967 stock listings in USD.
            WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM n WHERE i<7968)
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) SELECT i,'Stock','s'||i,'S'||i,'S'||i||' Inc',{t},{t} FROM n;
            INSERT INTO tickers(id,base,base_asset_id,base_decimals,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,created_at,updated_at)
                SELECT id,symbol,id,9,1,0,1,2,'USD',1,2,symbol,{t},{t} FROM assets WHERE id>1;
            -- A basket of five and an index of 65, weekly and daily over two years: 1,991 orders.
            INSERT INTO bots(id,user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES
                (1,1,1,'Bots::DcaMultiAsset',1,'{{\"quote_asset_id\":1,\"allocations\":{{\"2\":0.2,\"3\":0.2,\"4\":0.2,\"5\":0.2,\"6\":0.2}}}}','{{}}',{t},{t}),
                (2,1,1,'Bots::DcaIndex',1,'{{\"quote_asset_id\":1,\"num_coins\":65}}','{{}}',{t},{t});
            WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i+1 FROM n WHERE i<74)
            INSERT INTO bot_index_assets(bot_id,asset_id,ticker_id,in_index,created_at,updated_at) SELECT 2,i,i,1,{t},{t} FROM n;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1991)
            INSERT INTO transactions(bot_id,exchange_id,base,base_asset_id,quote,quote_asset_id,amount,amount_exec,price,quote_amount_exec,side,status,external_status,external_id,created_at,updated_at)
                SELECT CASE WHEN i%3=0 THEN 1 ELSE 2 END,1,'S'||(10+i%65),10+i%65,'USD',1,0.1,0.1,100,10,0,0,2,'o'||i,datetime('2024-01-01','+'||(i/3)||' days'),{t} FROM n;
            -- A ledger of 5,792 rows: a row per order, splits on the bots' venue, deposits.
            INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,quote_amount,quote_currency,raw_data,transacted_at,created_at,updated_at)
                SELECT 1,1,0,base,base_asset_id,amount,-10,'USD','{{}}',created_at,{t},{t} FROM transactions;
            INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at) VALUES
                (1,1,15,'S10',10,0,'{{\"corporate_action\":\"split\",\"split_ratio\":\"2:1\"}}','2024-06-01',{t},{t}),
                (1,1,15,'S11',NULL,0,'{{\"corporate_action\":\"split\",\"split_ratio\":\"3:1\"}}','2024-09-01',{t},{t});
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3799)
            INSERT INTO account_transactions(user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at)
                SELECT 1,1,4,'USD',1,100,'{{}}',datetime('2024-01-01','+'||(i%700)||' days'),{t},{t} FROM n;
            INSERT INTO {v2}(user_id,exchange_id,asset_id,free,synced_at,created_at,updated_at) SELECT DISTINCT 1,1,base_asset_id,1,{t},{t},{t} FROM transactions;
        ")).unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM account_transactions",[],|r|r.get::<_,i64>(0)).unwrap(),5792);
        let steps=Arc::new(AtomicU64::new(0));
        let counter=steps.clone();
        c.progress_handler(100,Some(move||{counter.fetch_add(100,Ordering::Relaxed);false}));
        let measure=|c:&rusqlite::Connection|{ steps.store(0,Ordering::Relaxed); let (revision,_)=super::revision(c,1,chrono::Utc::now()).unwrap(); (revision,steps.load(Ordering::Relaxed)) };
        let (before,alone)=measure(&c);
        // The rest of the install: 39,818 assets in all (150 of them currencies), and the other venues' listings.
        c.execute_batch(&format!("
            WITH RECURSIVE n(i) AS (SELECT 7969 UNION ALL SELECT i+1 FROM n WHERE i<39818)
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at)
                SELECT i,CASE WHEN i>39668 THEN 'Currency' ELSE 'Cryptocurrency' END,'c'||i,'C'||i,'C'||i,{t},{t} FROM n;
            INSERT INTO tickers(id,base,base_asset_id,base_decimals,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,created_at,updated_at)
                SELECT id,symbol,id,9,CASE WHEN id<11145 THEN 2 WHEN id<12846 THEN 3 ELSE 4 END,0,1,2,'USD',1,2,symbol||'/USD',{t},{t} FROM assets WHERE id BETWEEN 7969 AND 14535;
        ")).unwrap();
        let (after,crowded)=measure(&c);
        assert_eq!(before,after,"nothing the figures read changed");
        assert!(crowded<=alone+alone/50,"the fingerprint took {crowded} VM steps beside the rest of the install, {alone} without it");
        // The index rounds its chart by the coarsest quote precision of every tradable listing of its venue in its quote
        // (chart::quote_decimals), held or not; another venue's listings it never reads.
        c.execute("UPDATE tickers SET quote_decimals=0 WHERE id=9000",[]).unwrap();
        assert_eq!(measure(&c).0,after,"a listing on a venue the account never used");
        c.execute("UPDATE tickers SET quote_decimals=0 WHERE id=5000",[]).unwrap();
        let precision=measure(&c).0;
        assert_ne!(precision,after,"a never-held tradable listing in the index's venue and quote");
        // Which listings are tradable is what the index asks the market for (loading::symbols): one renamed in place, of
        // the same id and precision, changes the request.
        c.execute("UPDATE tickers SET ticker='RENAMED' WHERE id=5000",[]).unwrap();
        assert_ne!(measure(&c).0,precision,"a never-held tradable listing in the index's venue and quote renamed");
    }
    /// The rebalance rule's drift readout is kept with the figures: what it reads beyond them (the below-minimum flag, the
    /// members' targets) moves both the fingerprint and what stale figures are held to, so neither is shown once either
    /// changed; the rest of the bot's transient bookkeeping moves neither.
    #[test]
    fn the_drift_readout_inputs_move_the_fingerprint_and_the_stale_shape() {
        let c=rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
        let t="'2024-01-01'";
        c.execute_batch(&format!("
            INSERT INTO users(id,email,encrypted_password,created_at,updated_at) VALUES (1,'o@example.com','x',{t},{t});
            INSERT INTO exchanges(id,type,name,created_at,updated_at) VALUES (1,'Exchanges::Alpaca','Alpaca',{t},{t});
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) VALUES (1,'Fiat','usd','USD','US Dollar',{t},{t}),(2,'Stock','a','AAA','A',{t},{t});
            INSERT INTO bots(id,user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES
                (1,1,1,'Bots::DcaMultiAsset',2,'{{\"quote_asset_id\":1,\"rebalance_enabled\":true,\"allocations\":{{\"2\":1.0}}}}','{{}}',{t},{t});
            INSERT INTO tickers(id,base,base_asset_id,base_decimals,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,created_at,updated_at)
                VALUES (1,'AAA',2,9,1,0,1,2,'USD',1,2,'AAA',{t},{t});
            INSERT INTO bot_index_assets(id,bot_id,asset_id,ticker_id,in_index,target_allocation,created_at,updated_at) VALUES (1,1,2,1,1,1.0,{t},{t});
        ")).unwrap();
        let read=|c:&rusqlite::Connection|(super::revision(c,1,chrono::Utc::now()).unwrap().0,super::shape(c,1).unwrap());
        let (revision,shape)=read(&c);
        let figures=serde_json::json!({"bots":{"1":{"rebalance_info":"<small id=\"settings-rebalance-info\"></small>"}}});
        for (what,sql,moves) in [
            ("the below-minimum flag set","UPDATE bots SET transient_data=json_set(transient_data,'$.rebalance_below_minimum_at','2026-01-01T00:00:00Z')",true),
            ("a member's target","UPDATE bot_index_assets SET target_allocation=0.5",true),
            ("other bookkeeping","UPDATE bots SET transient_data=json_set(transient_data,'$.missed_quote_amount','5')",false),
        ] {
            c.execute_batch(&format!("SAVEPOINT edit; {sql};")).unwrap();
            let (after,now)=read(&c);
            assert_eq!(after!=revision,moves,"{what}: the fingerprint");
            let shown=super::stale_shown(figures.clone(),&shape,&now).unwrap();
            assert_eq!(shown["bots"].get("1").is_none(),moves,"{what}: the stale readout");
            c.execute_batch("ROLLBACK TO edit; RELEASE edit;").unwrap();
        }
    }
    /// What stale figures are held to (`shape`) finds each bot's listings from its distinct traded assets and names, by
    /// the venue's index: on a real-size venue (7,967 listings) under two bots, twice the orders cost little more. Looked
    /// up per listing, each listing re-read the bot's orders (193 M VM steps here, twice that for twice the orders): about
    /// 5 s on a real account, all of it holding the connection pages use. Counted in SQLite VM steps, which do not depend
    /// on the machine.
    #[test]
    fn the_shape_reads_no_orders_per_listing_at_real_sizes() {
        use std::sync::{Arc,atomic::{AtomicU64,Ordering}};
        let c=rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(&c).unwrap();
        let t="'2024-01-01'";
        c.execute_batch(&format!("
            INSERT INTO users(id,email,encrypted_password,created_at,updated_at) VALUES (1,'o@example.com','x',{t},{t});
            INSERT INTO exchanges(id,type,name,created_at,updated_at) VALUES (1,'Exchanges::Alpaca','Alpaca',{t},{t});
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) VALUES (1,'Fiat','usd','USD','US Dollar',{t},{t});
            WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM n WHERE i<7968)
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) SELECT i,'Stock','s'||i,'S'||i,'S'||i||' Inc',{t},{t} FROM n;
            INSERT INTO tickers(id,base,base_asset_id,base_decimals,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,created_at,updated_at)
                SELECT id,symbol,id,9,1,0,1,2,'USD',1,2,symbol,{t},{t} FROM assets WHERE id>1;
            INSERT INTO bots(id,user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES
                (1,1,1,'Bots::DcaMultiAsset',1,'{{\"quote_asset_id\":1,\"allocations\":{{\"2\":0.2,\"3\":0.2,\"4\":0.2,\"5\":0.2,\"6\":0.2}}}}','{{}}',{t},{t}),
                (2,1,1,'Bots::DcaIndex',1,'{{\"quote_asset_id\":1,\"num_coins\":65}}','{{}}',{t},{t});
            WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i+1 FROM n WHERE i<74)
            INSERT INTO bot_index_assets(bot_id,asset_id,ticker_id,in_index,created_at,updated_at) SELECT 2,i,i,1,{t},{t} FROM n;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1991)
            INSERT INTO transactions(bot_id,exchange_id,base,base_asset_id,quote,quote_asset_id,amount,amount_exec,price,quote_amount_exec,side,status,external_status,external_id,created_at,updated_at)
                SELECT CASE WHEN i%3=0 THEN 1 ELSE 2 END,1,'S'||(10+i%65),10+i%65,'USD',1,0.1,0.1,100,10,0,0,2,'o'||i,datetime('2024-01-01','+'||(i/3)||' days'),{t} FROM n;
        ")).unwrap();
        let steps=Arc::new(AtomicU64::new(0));
        let counter=steps.clone();
        c.progress_handler(100,Some(move||{counter.fetch_add(100,Ordering::Relaxed);false}));
        let measure=|c:&rusqlite::Connection|{ steps.store(0,Ordering::Relaxed); let shape=super::shape(c,1).unwrap(); (shape,steps.load(Ordering::Relaxed)) };
        let (before,alone)=measure(&c);
        assert_eq!(before["bots"].as_object().map(|bots|bots.len()),Some(2));
        // Twice the orders, of the same assets: the same listings, found with little more work.
        c.execute_batch(&format!("INSERT INTO transactions(bot_id,exchange_id,base,base_asset_id,quote,quote_asset_id,amount,amount_exec,price,quote_amount_exec,side,status,external_status,external_id,created_at,updated_at) \
            SELECT bot_id,exchange_id,base,base_asset_id,quote,quote_asset_id,amount,amount_exec,price,quote_amount_exec,side,status,external_status,'again-'||external_id,created_at,{t} FROM transactions")).unwrap();
        let (after,doubled)=measure(&c);
        assert_eq!(before["bots"],after["bots"],"the same rows and listings");
        assert!(doubled<=alone+alone/10,"the shape took {doubled} VM steps over twice the orders, {alone} over them once");
    }
    /// An account with a sell-only basket (bot 3, Gemini, BTC for dollars: 0.002 for 5 and 0.001 for 2.6) and one ledger
    /// row, and none of its bot sales published yet.
    fn seller(c:&rusqlite::Connection) {
        c.execute_batch(include_str!("../../../tests/fixtures/settings_primary_schema.sql")).unwrap();crate::sync::balance_store::fallback(c).unwrap();
        let t="'2026-01-01 00:00:00'";
        c.execute_batch(&format!("
            INSERT INTO users(id,email,encrypted_password,display_currency,created_at,updated_at) VALUES (1,'o@example.com','x','USD',{t},{t});
            INSERT INTO exchanges(id,type,name,created_at,updated_at) VALUES (2,'Exchanges::Gemini','Gemini',{t},{t});
            INSERT INTO assets(id,category,external_id,symbol,name,created_at,updated_at) VALUES (1,'Fiat','usd','USD','US Dollar',{t},{t}),(4,'Cryptocurrency','bitcoin','BTC','Bitcoin',{t},{t});
            INSERT INTO tickers(id,base,base_asset_id,base_decimals,exchange_id,minimum_base_size,minimum_quote_size,price_decimals,quote,quote_asset_id,quote_decimals,ticker,available,trading_enabled,created_at,updated_at)
                VALUES (3,'BTC',4,8,2,0,1,2,'USD',1,2,'btcusd',1,1,{t},{t});
            INSERT INTO bots(id,user_id,exchange_id,type,status,settings,transient_data,created_at,updated_at) VALUES
                (3,1,2,'Bots::DcaMultiAsset',1,'{{\"quote_asset_id\":1,\"allocations\":{{\"4\":1.0}}}}','{{}}',{t},{t});
            INSERT INTO transactions(id,bot_id,exchange_id,base,base_asset_id,quote,quote_asset_id,amount,amount_exec,price,quote_amount_exec,side,status,external_status,external_id,transaction_type,created_at,updated_at) VALUES
                (3,3,2,'BTC',4,'USD',1,0.002,0.002,2500,5,1,0,2,'o3','REGULAR','2026-03-02 14:30:00',{t}),
                (4,3,2,'BTC',4,'USD',1,0.001,0.001,2600,2.6,1,0,2,'o4','REGULAR','2026-03-03 14:30:00',{t});
            INSERT INTO account_transactions(id,user_id,exchange_id,entry_type,base_currency,base_asset_id,base_amount,raw_data,transacted_at,created_at,updated_at)
                VALUES (1,1,2,4,'BTC',4,0.003,'{{}}','2026-03-01 10:00:00',{t},{t});
        ")).unwrap();
    }
    /// The tracker job's publication of bot sales whose lots cost 4 and 2 dollars, known.
    fn publish_known(c:&rusqlite::Connection,now:chrono::DateTime<chrono::Utc>) {
        use crate::{figures::{at::At,dec::Dec},tracker::{cache,walk::{BotSale,Summary,Walked}}};
        let sale=|order,amount:&str,cost:&str|BotSale{order,at:At(order),amount:Dec::strict(amount).unwrap(),quote:"USD".into(),cost:Dec::strict(cost).unwrap(),known:true};
        let walked=Walked{venues:vec![],whole:Summary::empty(),terms:vec![],bot_sales:vec![sale(3,"0.002","4"),sale(4,"0.001","2")]};
        let tx=c.unchecked_transaction().unwrap();
        let fenced=crate::engine::model::fence_versions(&tx,&[]).unwrap();
        assert!(cache::publish(&fenced,1,&cache::version(&fenced,1).unwrap(),Some(&walked),now).unwrap());
        tx.commit().unwrap();
    }
    /// The fill's last pass: the account's figures rendered over a market cache filled from Gemini's price feed.
    async fn rendered(c:&rusqlite::Connection,cache:&mut Cache,now:At)->(Value,super::super::Slots,Option<Sales>) {
        let wire=ScriptedTransport::from_script(&serde_json::json!({"GET /v1/pricefeed":[{"status":200,"body":[{"pair":"BTCUSD","price":"2600","percentChange24h":"0.0"}]}],
            "GET /v2/candles/btcusd/1day":[{"status":200,"body":[]}]}));
        for _ in 0..4 {
            let reader=Reader::new(cache,now.utc().timestamp()).with_current(c).with_symbols(symbols(c,1).unwrap());
            let out=budget::within(||super::super::kept_account(c,1,&reader,now,"en","")).unwrap();
            if !reader.pending() { return out; }
            let demands=reader.demands();
            cache.fill(&wire,demands,now.utc().timestamp()).await;
        }
        panic!("the market cache never settled");
    }
    fn pnl_shown(shown:&Option<Value>)->Option<bool> { shown.as_ref().map(|v|v["bots"]["3"]["metrics"].as_str().unwrap_or_default().contains("Realised P/L")) }
    /// D-SELL-ONLY-*: figures are held to the bot sales they were rendered from, not to the revision or shape a fill read
    /// before them. Sales published while the fill ran, then gone cold again (a transfer unlinked) before the page reads:
    /// the revision and the shape are back at the values the fill read, and still the kept P/L is not shown, on the Ready
    /// path or the Stale one; the queue's pass replaces it with no further publication or revision change. And the mirror.
    #[tokio::test]
    async fn figures_rendered_from_sales_published_mid_fill_are_held_to_them() {
        let c=rusqlite::Connection::open_in_memory().unwrap();
        seller(&c);
        let now=At::from_sql("2026-03-18 12:00:00").unwrap();
        let wall=now.utc();
        let clock=FixedClock(wall);
        let keys:std::collections::BTreeSet<(String,String)>=[("en".to_string(),String::new())].into();
        let fresh=||{ let mut cache=Cache::default(); cache.produced_by(Producer::no_alpaca(1,None).with_ibkr(crate::figures::page_market::KeyRow::new(1,None))); cache.set_stamp(now); cache };
        let snapshots=|cache:&Cache,revision:u64|[Snapshot::Ready(cache.clone(),now,revision,None,i64::MAX),Snapshot::Stale(cache.clone(),now,revision,i64::MAX)];
        let show=|snapshot:&Snapshot|render(&c,1,snapshot,"en","","",&clock).unwrap();
        // The fill reads the revision and the shape while the sales are cold ...
        let (revision,shape)=(super::revision(&c,1,wall).unwrap().0,super::shape(&c,1).unwrap());
        // ... the tracker job publishes them, and the fill's pass renders from them.
        publish_known(&c,wall);
        let mut cache=fresh();
        let figures=rendered(&c,&mut cache,now).await;
        assert!(figures.0["bots"]["3"]["metrics"].as_str().unwrap().contains("+1.60"),"{}",figures.0);
        cache.keep(kept_key(revision,now,"en",""),kept_value(figures,&FxDeps::default()));
        cache.keep(shape_key(revision),std::sync::Arc::new(shape.clone()));
        // The transfer is unlinked: the sales read cold again, and what the fill read is current once more.
        c.execute("UPDATE account_transactions SET updated_at='2026-03-18 11:00:00' WHERE id=1",[]).unwrap();
        assert_eq!((super::revision(&c,1,wall).unwrap().0,super::shape(&c,1).unwrap()),(revision,shape.clone()));
        for snapshot in snapshots(&cache,revision) { assert_eq!(show(&snapshot),None,"kept figures of other sales are loading"); }
        // The queue's pass renders them anew from this cache, with nothing else moved.
        assert!(matches!(keep(&c,1,&cache,now,revision,&keys,&FxSnapshot::default(),"",wall.timestamp()),Kept::Done));
        for snapshot in snapshots(&cache,revision) { assert_eq!(pnl_shown(&show(&snapshot)),Some(false),"Sold and Received, no P/L"); }
        // The mirror: rendered cold, then the sales are published (the revision moves; the Stale path does not read it).
        let c2=rusqlite::Connection::open_in_memory().unwrap();
        seller(&c2);
        let (revision,shape)=(super::revision(&c2,1,wall).unwrap().0,super::shape(&c2,1).unwrap());
        let mut cache=fresh();
        let figures=rendered(&c2,&mut cache,now).await;
        cache.keep(kept_key(revision,now,"en",""),kept_value(figures,&FxDeps::default()));
        cache.keep(shape_key(revision),std::sync::Arc::new(shape));
        let stale=Snapshot::Stale(cache.clone(),now,revision,i64::MAX);
        assert_eq!(pnl_shown(&render(&c2,1,&stale,"en","","",&clock).unwrap()),Some(false));
        publish_known(&c2,wall);
        assert_eq!(render(&c2,1,&stale,"en","","",&clock).unwrap(),None,"figures of cold sales once they are published");
        assert!(matches!(keep(&c2,1,&cache,now,revision,&keys,&FxSnapshot::default(),"",wall.timestamp()),Kept::Overtaken),"the sales moved the revision");
        let current=super::revision(&c2,1,wall).unwrap().0;
        assert!(matches!(keep(&c2,1,&cache,now,current,&keys,&FxSnapshot::default(),"",wall.timestamp()),Kept::Done));
        assert_eq!(pnl_shown(&render(&c2,1,&Snapshot::Ready(cache.clone(),now,current,None,i64::MAX),"en","","",&clock).unwrap()),Some(true),"refilled with the P/L");
    }
    /// An account with no sell-only bot never reads the bot sales: publishing them (whatever they hold) moves neither its
    /// fingerprint nor the SQLite VM steps it takes; one sell-only bot makes them part of it.
    #[test]
    fn an_account_with_no_sell_only_bot_reads_no_sales() {
        use std::sync::{Arc,atomic::{AtomicU64,Ordering}};
        let c=rusqlite::Connection::open_in_memory().unwrap();
        seller(&c);
        c.execute("UPDATE transactions SET side=0 WHERE id=3",[]).unwrap();
        let wall=At::from_sql("2026-03-18 12:00:00").unwrap().utc();
        let steps=Arc::new(AtomicU64::new(0));
        let counter=steps.clone();
        c.progress_handler(1,Some(move||{counter.fetch_add(1,Ordering::Relaxed);false}));
        let measure=|c:&rusqlite::Connection|{ steps.store(0,Ordering::Relaxed); let (revision,_)=super::revision(c,1,wall).unwrap(); (revision,steps.load(Ordering::Relaxed)) };
        let before=measure(&c);
        publish_known(&c,wall);
        assert_eq!(crate::figures::basis::dependency(&c,1,wall).unwrap(),None);
        assert_eq!(measure(&c),before,"no sales read");
        c.execute("UPDATE transactions SET side=1 WHERE id=3",[]).unwrap();
        assert!(crate::figures::basis::dependency(&c,1,wall).unwrap().is_some_and(|stamp|stamp!=0));
    }
    #[test]
    fn stored_text_that_looks_like_a_placeholder_gets_no_token() {
        let kept=serde_json::json!({"bots":{"1":{"metrics":"<img src=\"https://images.example/figuresFormTokenPlaceholder7f3a9c.png\">"}}});
        assert_eq!(super::with_token(&kept,&vec![],"secret"),kept);
    }
    #[test]
    fn kept_figures_take_each_request_s_own_token_in_each_form_only() {
        // Two forms; stored text around them that holds a marker-like string, a token field and the token itself.
        let field="<input type=\"hidden\" name=\"authenticity_token\" value=\"a+b&amp;c&quot;\" autocomplete=\"off\" />";
        let metrics="<img src=\"figuresFormTokenPlaceholder7f3a9c\" alt=\"x\"><form><button></button></form><td>value=\"\" name=\"authenticity_token\"</td><form><button></button></form>";
        let first=metrics.find("</form>").unwrap();
        let second=metrics.rfind("</form>").unwrap();
        let kept=serde_json::json!({"bots":{"1":{"metrics":metrics,"tile":"<div>value=\"\"</div>"},"2":{"metrics":metrics}}});
        let slots=vec![("1".to_string(),vec![first,second])];
        let out=super::with_token(&kept,&slots,"a+b&c\"");
        assert_eq!(out["bots"]["1"]["metrics"],metrics.replace("</form>",&format!("{field}</form>")));
        assert_eq!(out["bots"]["1"]["tile"],kept["bots"]["1"]["tile"]);
        assert_eq!(out["bots"]["2"],kept["bots"]["2"],"a bot with no slots is as rendered");
        assert_eq!(super::with_token(&kept,&slots,""),kept,"a broadcast takes the kept fragment as it is");
    }
    #[test]
    fn many_resolved_names_stay_one_compound_term() {
        let c=rusqlite::Connection::open_in_memory().unwrap();
        let sql=format!("SELECT count(*) FROM (SELECT 0{})",super::ids_source(1..=2000));
        let n:i64=c.query_row(&sql,[],|r|r.get(0)).unwrap();
        assert_eq!(n,2001);
        assert_eq!(super::ids_source(std::iter::empty()),"");
    }
}

/// A modal's cached-only prices. Reader records cache misses but this path never dispatches them.
pub(crate) fn cached_market(c:&Connection,app:&App,user:i64)->Result<Cache,WebError> {
    let info=read_info(c,app,user)?;
    Ok(app.figure_service.stale(user,&info.identity,app.now().timestamp()).map(|(cache,_,_)|cache).unwrap_or_default())
}
