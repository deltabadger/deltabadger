//! A broker's own listing matched to our assets (rust/src/jobs/broker_listings.rs): what matches, what is skipped and why, and
//! that only a listing read to its end exists. What it does to a bot's pair is in buy_only.rs.
use deltabadger::jobs::broker_listings::{matches, Complete, Listed, Ours, Skip};

const APPLE: &str = "US0378331005";
const SHELL: &str = "GB00BP6MXD84";
fn s(v: &str) -> Option<String> { (!v.is_empty()).then(|| v.to_string()) }
/// `[code, symbol, exchange, type, ISIN, CUSIP]`, "" for what the broker does not say.
fn row(v: [&str; 6]) -> Listed { Listed { code: v[0].into(), symbol: s(v[1]), exchange: s(v[2]), kind: s(v[3]), isin: s(v[4]), cusip: s(v[5]), ..Default::default() } }
/// `[listing, type, ISINs]`.
fn ours(rows: &[[&str; 3]]) -> Vec<Ours> {
    rows.iter().enumerate().map(|(i, v)| Ours { id: i as i64, listing: s(v[0]), kind: s(v[1]), isins: v[2].split(',').filter(|i| !i.is_empty()).map(String::from).collect(), ..Default::default() }).collect()
}

#[test]
fn a_share_matches_on_evidence_both_sides_state() {
    let apple = ["NASDAQ:AAPL", "stock", APPLE];
    let bare = ["NASDAQ:AAPL", "stock", ""]; // no ISIN here
    type Case = (&'static str, [&'static str; 6], Vec<[&'static str; 3]>, Result<usize, Skip>);
    let cases: Vec<Case> = vec![
        ("the ISIN", ["1", "", "NASDAQ", "", APPLE, ""], vec![apple], Ok(0)),
        ("the ISIN, whatever the broker calls the share", ["1", "AAPL.O", "NASDAQ", "stock", APPLE, ""], vec![apple], Ok(0)),
        ("another ISIN under our symbol", ["1", "AAPL", "NASDAQ", "stock", "US5949181045", ""], vec![apple], Err(Skip::Conflict)),
        ("the ISIN on a listing abroad", ["1", "APC", "XETRA", "stock", APPLE, ""], vec![apple], Err(Skip::NotUs)),
        ("the ISIN on a listing not named", ["1", "AAPL", "", "stock", APPLE, ""], vec![apple], Err(Skip::Missing)),
        ("the ISIN with another type", ["1", "AAPL", "NASDAQ", "etf", APPLE, ""], vec![apple], Err(Skip::Conflict)),
        ("the CUSIP inside a US ISIN", ["1", "", "NASDAQ", "", "", "037833100"], vec![apple], Ok(0)),
        ("another CUSIP under our symbol", ["1", "AAPL", "NASDAQ", "stock", "", "594918104"], vec![apple], Err(Skip::Conflict)),
        ("the ISIN with another CUSIP", ["1", "", "NASDAQ", "", APPLE, "594918104"], vec![apple], Err(Skip::Conflict)),
        ("no CUSIP inside a British ISIN: the listing decides", ["1", "SHEL", "NYSE", "stock", "", "780259305"], vec![["NYSE:SHEL", "stock", SHELL]], Ok(0)),
        ("symbol, exchange and type", ["1", "AAPL", "NASDAQ", "stock", "", ""], vec![bare], Ok(0)),
        ("the same without an ISIN of ours", ["1", "AAPL", "NASDAQ", "stock", APPLE, ""], vec![bare], Ok(0)),
        ("the same symbol on another exchange", ["1", "AAPL", "NYSE", "stock", "", ""], vec![bare], Err(Skip::Unknown)),
        ("no exchange", ["1", "AAPL", "", "stock", "", ""], vec![bare], Err(Skip::Unknown)),
        ("no type", ["1", "AAPL", "NASDAQ", "", "", ""], vec![bare], Err(Skip::Missing)),
        ("another type", ["1", "AAPL", "NASDAQ", "etf", "", ""], vec![bare], Err(Skip::Conflict)),
        ("no type of ours", ["1", "AAPL", "NASDAQ", "stock", "", ""], vec![["NASDAQ:AAPL", "", ""]], Err(Skip::Missing)),
        ("two of ours with the ISIN", ["1", "", "NASDAQ", "", APPLE, ""], vec![apple, ["NYSE:AAPL", "stock", APPLE]], Err(Skip::Several)),
        ("the ISIN of one, the symbol of another", ["1", "MSFT", "NASDAQ", "stock", APPLE, ""], vec![apple, ["NASDAQ:MSFT", "stock", "US5949181045"]], Err(Skip::Several)),
        ("one of the two ISINs we have", ["1", "AAPL", "NASDAQ", "stock", APPLE, ""], vec![["NASDAQ:AAPL", "stock", "US0378331005,US5949181045"]], Err(Skip::Missing)),
        ("no code", ["", "AAPL", "NASDAQ", "stock", APPLE, ""], vec![apple], Err(Skip::Missing)),
        ("a blank code", [" \t", "AAPL", "NASDAQ", "stock", APPLE, ""], vec![apple], Err(Skip::Missing)),
        ("a share we do not have", ["1", "ZZZ", "NASDAQ", "stock", "", ""], vec![apple], Err(Skip::Unknown)),
    ];
    for (name, listed, assets, want) in cases { assert_eq!(matches(&[row(listed)], &ours(&assets)), [want], "{name}"); }
}

#[test]
fn two_rows_for_one_share_or_one_code_match_nothing() {
    let assets = ours(&[["NASDAQ:AAPL", "stock", APPLE], ["NASDAQ:MSFT", "stock", ""]]);
    let (one, two) = (row(["1", "AAPL", "NASDAQ", "stock", APPLE, ""]), row(["2", "AAPL", "NASDAQ", "stock", APPLE, ""]));
    let msft = row(["3", "MSFT", "NASDAQ", "stock", "", ""]);
    assert_eq!(matches(&[one.clone(), two, msft.clone()], &assets), [Err(Skip::Several), Err(Skip::Several), Ok(1)]);
    let nameless = Listed { code: " ".into(), ..one.clone() };
    assert_eq!(matches(&[one.clone(), nameless.clone(), nameless], &assets), [Ok(0), Err(Skip::Missing), Err(Skip::Missing)], "a row without a code takes nothing from another");
    assert_eq!(matches(&[one, Listed { code: "1".into(), ..msft }], &assets), [Err(Skip::Several), Err(Skip::Several)]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_listing_exists_only_once_its_last_page_is_read() {
    let page = |fail: Option<&'static str>, last: Option<&'static str>| move |cursor: Option<String>| async move {
        match cursor.as_deref() {
            None => Ok((vec![row(["1"; 6])], Some("b".to_string()))),
            Some("b") if fail.is_some() => Err(fail.unwrap().to_string()),
            Some(_) => Ok((vec![row(["2"; 6])], last.map(String::from))),
        }
    };
    assert!(Complete::read(page(None, None)).await.is_ok());
    assert_eq!(Complete::read(page(Some("page b failed"), None)).await.err().as_deref(), Some("page b failed"));
    assert!(Complete::read(page(None, Some("b"))).await.err().unwrap().contains("twice"), "a cursor that never ends");
}
