//! One validation boundary used by browser saves, rechecks and the scheduler (Exchanges::Alpaca#get_api_key_validity).
use crate::web::WebError;
pub enum Validity {
    Correct,
    Incorrect,
    /// A key a venue reports the permissions of (Kraken), holding the wrong ones: incorrect, and the message names them.
    Permissions { missing: Vec<String>, forbidden: Vec<String> },
    Pending(Diagnostic),
    /// IBKR: the consumer key is registered and IBKR has not activated it yet (ApiKey's :pending_activation).
    PendingActivation,
    /// IBKR: correct, naming the one account its login holds. The write that stores it binds the key to that account
    /// (`venue::ibkr_account::bind`), or refuses it as incorrect when the key is bound to another.
    Account(String),
}
/// Credential material and its producer are captured together, before any request.
pub(crate) struct ValidationHandle {
    credentials:crate::crypto::Credentials,
    producer:crate::engine::model::CredentialVersion,
    /// #710 7b §2: where an IBKR check's accounts read is numbered, and the number it took (its verdict is acted on only
    /// while that read is its login's latest).
    reads:Option<crate::venue::ibkr_account::Reads>,
    taken:std::sync::Mutex<Option<crate::venue::ibkr_account::Taken>>,
    /// PLAN-okx-eea: the OKX host the last check authenticated the key on (None: no host did, or not OKX).
    okx_region:std::sync::Mutex<Option<crate::venue::okx::OkxRegion>>,
}
impl ValidationHandle {
    pub(crate) fn stored(credentials:crate::crypto::Credentials,producer:crate::engine::model::CredentialVersion)->Self {
        Self{credentials,producer,reads:None,taken:Default::default(),okx_region:Default::default()}
    }
    pub(crate) fn with_reads(mut self,reads:Option<crate::venue::ibkr_account::Reads>)->Self { self.reads=reads; self }
    /// The login digest and read number of the last IBKR check (None: unnumbered, or no read was made).
    pub(crate) fn taken(&self)->Option<(String,crate::venue::ibkr_account::Taken)> {
        let taken=*self.taken.lock().unwrap_or_else(|p|p.into_inner());
        self.reads.as_ref().zip(taken).map(|(r,t)|(r.digest.clone(),t))
    }
    pub(crate) fn credentials(&self)->&crate::crypto::Credentials { &self.credentials }
    /// Where the last OKX check authenticated the key; None leaves a stored region as it is (PLAN-okx-eea R2.1).
    pub(crate) fn okx_region(&self)->Option<crate::venue::okx::OkxRegion> { *self.okx_region.lock().unwrap_or_else(|p|p.into_inner()) }
    pub(crate) fn producer(&self)->&crate::engine::model::CredentialVersion { &self.producer }
    /// Alpaca's check on `url` (the key's own paper or live host), with its account read's identity (#710 slice 9: the
    /// check's own GET /v2/account, observed; no request more).
    pub(crate) async fn check(&self,url:&str,kind:i64)->Result<Checked,WebError> {
        let (value,observed)=check_identified(url,&self.credentials,kind).await?;
        let produced=|value|->Result<_,WebError>{Ok(crate::engine::model::Produced::new(value,Some(self.producer.clone())))};
        Ok((produced(value)?,Some(observed)))
    }
    /// `check` on the venue the key belongs to: Alpaca's account read, or Kraken's, Binance's and KuCoin's own key checks
    /// (`key_check`), through the venue's proxy when one is configured (ExchangeProxy.for).
    /// With what the key's account-identity read came to, where one was made (`key_check::check_identified`).
    pub(crate) async fn check_on(&self,app:&crate::web::App,venue:&str,kind:i64)->Result<Checked,WebError> {
        let Some(name)=crate::venue::registry::key_check_proxy(venue) else {return self.check(&app.alpaca_trading_url(&self.credentials),kind).await};
        let base=app.venue_key_url(venue);
        let cipher=app.cipher.clone();
        let egress=app.db(move|c|Ok(crate::venue::live::egress(c,&cipher,&|k|std::env::var(k).ok(),name,&crate::venue::http::client()))).await?;
        Ok(self.check_via(venue,&base,egress.map(|(client,_)|client),kind).await)
    }
    /// The key check of `venue` (a `registry::key_check_proxy` venue) sent to `base` through `egress` (the venue's proxy client, or why there is none).
    pub(crate) async fn check_via(&self,venue:&str,base:&str,egress:Result<reqwest::Client,String>,kind:i64)->Checked {
        let (value,observed)=match egress {
            // #710 7b: IBKR's check names its account; that is its identity read (`Observed::Read`), recorded as any venue's.
            Ok(client) if venue==crate::venue::ibkr::IBKR=>{
                let (value,taken)=super::key_check::ibkr_validity(base,client,&self.credentials,&self.producer,self.reads.clone()).await;
                *self.taken.lock().unwrap_or_else(|p|p.into_inner())=taken;
                let observed=match &value {Validity::Account(id)=>crate::identity::AccountId::ibkr(id).map(crate::identity::Observed::Read),_=>None};
                (value,observed)
            }
            Ok(client)=>{
                let (value,observed,region)=super::key_check::check_identified_captured(venue,base,client,&self.credentials,kind,Some(&self.producer)).await;
                *self.okx_region.lock().unwrap_or_else(|p|p.into_inner())=region;
                (value,observed)
            }
            Err(why)=>(Validity::Pending(Diagnostic{text:why,status:None,body:String::new(),refusal:false, shown: None}),None),
        };
        (crate::engine::model::Produced::new(value,Some(self.producer.clone())),observed)
    }
}
/// A key check's verdict, and its account-identity read when one was made. Both are published under the verdict's fence.
pub(crate) type Checked=(crate::engine::model::Produced<Validity>,Option<crate::identity::Observed>);
/// `refusal`: Rust's own refusal made before any request (KuCoin account mode). Its text is trusted and is the log line;
/// a venue's text never is.
/// `shown`: the refusal reason the user reads in place of the generic failure (a typed OKX cause, `OkxCause::reason`).
pub struct Diagnostic { pub text: String, pub status: Option<u16>, pub body: String, pub refusal: bool, pub shown: Option<String> }
impl Diagnostic {
    /// The log line's account: the venue's whole answer, and Rust's own reading of it where that adds something (a
    /// transport failure, "Kraken returned no permission list"). Its callers scrub it, then `http::log_line`.
    pub fn log_text(&self)->String {
        if self.refusal { return self.text.clone() }
        let answer=crate::venue::http::diagnostic(self.status,&self.body);
        if self.text.trim().is_empty()||self.body.contains(self.text.as_str()) {answer} else {format!("{answer}; {}",self.text)}
    }
    /// What is stored of it (a key's last error, a job's), which can reach a page: never the venue's text.
    pub fn summary(&self)->String { if self.refusal { return self.text.clone() } crate::venue::http::summary(self.status,&self.body) }
}
fn pending(status:Option<u16>,body:&str,text:impl Into<String>)->Validity {
    Validity::Pending(Diagnostic{status,body:body.into(),text:text.into(),refusal:false, shown: None})
}
pub async fn check(url: &str, key: &crate::crypto::Credentials, kind: i64) -> Result<Validity, WebError> { Ok(check_identified(url, key, kind).await?.0) }
/// `check`, with what its GET /v2/account stated of the key's account (`identity::alpaca_answer`, read from the raw answer
/// before anything else reads it), whatever the check concludes after it (#710 slice 9).
pub async fn check_identified(url: &str, key: &crate::crypto::Credentials, kind: i64) -> Result<(Validity, crate::identity::Observed), WebError> {
    let mut observed = crate::identity::Observed::Failed("transport".into());
    let value = check_observed(url, key, kind, &mut observed).await?;
    Ok((value, observed))
}
async fn check_observed(url: &str, key: &crate::crypto::Credentials, kind: i64, observed: &mut crate::identity::Observed) -> Result<Validity, WebError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| WebError::Config("cannot initialize key validator".into()))?;
    let account = client
        .get(format!("{}/v2/account", url))
        .header("APCA-API-KEY-ID", &key.key)
        .header("APCA-API-SECRET-KEY", &key.secret)
        .send()
        .await;
    let response = match account {
        Ok(r) => r,
        Err(_) => return Ok(pending(None,"","validation request failed")),
    };
    let status = response.status().as_u16();
    // An answer whose body cannot be read is a transient non-verdict (Alpaca branch review r1 #4).
    let Ok(body) = response.text().await else { return Ok(pending(Some(status),"","validation request failed")) };
    *observed = crate::identity::alpaca_answer(status, &body);
    // The raw answer is the diagnostic's: every sink scrubs it, and a scrub that finds a credential falls back to its status and code.
    let metadata=body.clone();
    let body=key.venue_text(&body);
    // D-ALPACA-STATUS-VERDICT (#710 slice 9, review r1 #3): the verdict is the status, never the text. Only a 401 on the key's
    // own host refuses it; a 5xx or a 429 saying "unauthorized" is the venue's trouble (2.x matched a read-only key's text).
    if status == 401 {return Ok(Validity::Incorrect);}
    let value: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return Ok(pending(Some(status),&metadata,&body)),
    };
    if !(200..300).contains(&status) {
        return Ok(pending(Some(status),&metadata,
            value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or(&body),
        ));
    }
    if kind == 2 {
        let response = client
            .get(format!("{}/v2/positions", url))
            .header("APCA-API-KEY-ID", &key.key)
            .header("APCA-API-SECRET-KEY", &key.secret)
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            Err(_) => return Ok(pending(None,"","validation request failed")),
        };
        let status=response.status().as_u16();let successful=response.status().is_success();
        // A positions body that cannot be read keeps the account read before it: a transient verdict (review r1 #4).
        let Ok(text) = response.text().await else { return Ok(pending(Some(status),"","validation request failed")) };
        let metadata=text.clone();
        let text=key.venue_text(&text);
        if !successful {
            let value=serde_json::from_str::<serde_json::Value>(&text).ok();
            let message=value.as_ref().and_then(|v|v.get("message")).and_then(|v|v.as_str()).unwrap_or(&text);
            return Ok(if status==401 {Validity::Incorrect} else {pending(Some(status),&metadata,message)});
        }
        let positions=match serde_json::from_str::<serde_json::Value>(&text){
            Ok(serde_json::Value::Array(positions))=>positions,
            _=>return Ok(pending(Some(status),&metadata,"positions validation is unreadable")),
        };
        // 2.x checks these after both calls, even for get_balances(asset_ids: []).
        if value.get("cash").is_none_or(serde_json::Value::is_null){
            return Ok(pending(Some(status),&metadata,"the account has no cash figure"));
        }
        if positions.iter().any(|position|matches!(position.get("asset_class").and_then(serde_json::Value::as_str),Some("us_equity"|"crypto"))
            && position.get("symbol").and_then(serde_json::Value::as_str).is_none_or(crate::v2::blank)){
            return Ok(pending(Some(status),&metadata,"a position without a symbol"));
        }
        return Ok(Validity::Correct);
    }
    // 2.x: a 200 that parses to anything but a Hash is a Failure, never a verdict.
    if !value.is_object() {return Ok(pending(Some(status),&metadata,"the key check answer is unreadable"));}
    Ok(
        if value.get("status").and_then(|v| v.as_str()) == Some("ACTIVE") {
            Validity::Correct
        } else {
            Validity::Incorrect
        },
    )
}
