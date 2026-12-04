//! Every pure rule of rust/src/figures against what 2.x recorded.
use deltabadger::figures::at::At;
use deltabadger::figures::dec::Dec;
use deltabadger::figures::json::{self, J};
use deltabadger::figures::num::{float_to_s, oj_float, Num, NumError};
use serde_json::Value;

fn vectors() -> Value { serde_json::from_str(include_str!("fixtures/figures_vectors.json")).expect("figures_vectors.json parses") }
fn float(v: &Value) -> f64 { f64::from_bits(u64::from_str_radix(v.as_str().unwrap(), 16).unwrap()) }
fn num(v: &Value) -> Num {
    if let Some(i) = v.get("i") { return Num::Int(i.as_i64().unwrap()); }
    if let Some(d) = v.get("d") { return Num::Dec(Dec::parse(d.as_str().unwrap()).unwrap()); }
    Num::Float(float(&v["f"]))
}
/// A Num as the recorder tags one, so a kind that differs is a difference.
fn tagged(n: &Num) -> Value {
    match n {
        Num::Int(i) => serde_json::json!({ "i": i }),
        Num::Dec(d) => serde_json::json!({ "d": d.to_s_f() }),
        Num::Float(f) => serde_json::json!({ "f": format!("{:016x}", f.to_bits()) }),
    }
}

#[test]
fn a_float_prints_as_v2_prints_it_and_as_v2_json_does() {
    let v = vectors();
    let (to_s, oj) = (v["float_to_s"].as_array().unwrap(), v["oj_float"].as_array().unwrap());
    assert!(to_s.len() > 1_200 && oj.len() > 1_200);
    let wrong: Vec<String> = to_s.iter().filter(|c| float_to_s(float(&c[0])) != c[1].as_str().unwrap()).map(|c| format!("to_s {c} gave {}", float_to_s(float(&c[0]))))
        .chain(oj.iter().filter(|c| oj_float(float(&c[0])) != c[1].as_str().unwrap()).map(|c| format!("json {c} gave {}", oj_float(float(&c[0])))))
        .collect();
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong[..wrong.len().min(10)].join("\n"));
    // The fallback is exercised, and so is the loss: sixteen digits are not always the double 2.x computed.
    assert!(oj.iter().any(|c| c[1].as_str().unwrap().len() > 17 && float_to_s(float(&c[0])) == c[1].as_str().unwrap()));
    assert!(oj.iter().any(|c| c[1].as_str().unwrap().parse::<f64>().unwrap() != float(&c[0])), "no vector shows the sixteen-digit loss");
}

#[test]
fn every_recorded_operation_keeps_v2s_value_and_kind() {
    let v = vectors();
    let cases = v["num"].as_array().unwrap();
    assert_eq!(cases.len(), 11_200);
    let (mut wrong, mut negative_zeros) = (vec![], 0);
    for c in cases {
        let (a, b) = (num(&c[1]), num(&c[2]));
        let got = match c[0].as_str().unwrap() {
            "+" => a.add(&b), "-" => a.sub(&b), "*" => a.mul(&b), "/" => a.div(&b),
            "<=>" => a.compare(&b).map(|o| Num::Int(o as i64)),
            "min" => Num::min2(a.clone(), b.clone()), "max" => Num::max2(a.clone(), b.clone()),
            other => panic!("unknown op {other}"),
        };
        let got = match &got { Ok(n) => tagged(n), Err(_) => serde_json::json!({ "raise": "not a number" }) };
        // 2.x's BigDecimal has a negative zero (0 x -1 is -0.0) and 2.x prints it: the sign is part of the answer.
        if c[3]["d"] == "-0.0" { negative_zeros += 1; }
        if got != c[3] { wrong.push(format!("{c} gave {got}")); }
    }
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), cases.len(), wrong[..wrong.len().min(15)].join("\n"));
    assert!(negative_zeros > 100, "only {negative_zeros} answers are the negative zero");
}

#[test]
fn predicates_conversions_and_rounding_match_v2() {
    let v = vectors();
    for c in v["predicates"].as_array().unwrap() {
        let n = num(&c[0]);
        assert_eq!((n.is_zero(), n.is_positive(), n.is_negative()), (c[1].as_bool().unwrap(), c[2].as_bool().unwrap(), c[3].as_bool().unwrap()), "{c}");
        assert_eq!(tagged(&Num::Dec(n.to_d().unwrap())), c[4], "to_d {c}");
        assert_eq!(n.to_f().to_bits(), float(&c[5]).to_bits(), "to_f {c}");
    }
    let rounds = v["round"].as_array().unwrap();
    assert!(rounds.len() >= 80);
    for c in rounds { assert_eq!(tagged(&num(&c[0]).round(c[1].as_i64().unwrap()).unwrap()), c[2], "{c}"); }
}

fn j(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Number(n) => n.as_i64().map(J::Int).unwrap_or_else(|| J::Float(n.as_f64().unwrap())),
        Value::String(s) => J::Str(s.clone()),
        Value::Array(a) => J::Arr(a.iter().map(j).collect()),
        Value::Object(o) => J::Obj(o.iter().map(|(k, v)| (k.clone(), j(v))).collect()),
    }
}

#[test]
fn json_text_and_times_are_written_as_v2_writes_them() {
    let v = vectors();
    for c in v["json"].as_array().unwrap() { assert_eq!(j(&c[0]).write(), c[1].as_str().unwrap()); }
    let times = v["times"].as_array().unwrap();
    assert_eq!(times.len(), 64);
    // A zone at no offset that is not UTC, and UTC itself.
    assert!(times.iter().any(|c| c[1] == "London" && c[3].as_str().unwrap().ends_with("+00:00\"")) && times.iter().any(|c| c[1] == "London" && c[3].as_str().unwrap().ends_with("+01:00\"")));
    assert!(times.iter().any(|c| c[1] == "UTC" && c[3].as_str().unwrap().ends_with("Z\"")));
    for c in times {
        let at = At(c[0].as_i64().unwrap()).utc();
        let zone = deltabadger::web::timezone::zone(c[1].as_str().unwrap()).unwrap();
        let text = json::time(&at.with_timezone(&zone), c[2].as_u64().unwrap() as usize);
        assert_eq!(J::Str(text).write(), c[3].as_str().unwrap(), "{c}");
    }
    // A text is read as a number only where it is a clean decimal, and then as String#to_d reads it. What 2.x
    // reads off the front of anything else ("12abc" is 12), and its Infinity and NaN, are no figure here.
    let strings = v["to_d"].as_array().unwrap();
    assert_eq!(strings.len(), 49);
    let (mut read, mut refused) = (0, vec![]);
    for c in strings {
        match Dec::strict(c[0].as_str().unwrap()) {
            Ok(d) => { assert_eq!(d.to_s_f(), c[1].as_str().unwrap(), "{:?}.to_d", c[0]); read += 1; }
            Err(error) => { assert_eq!(error, NumError::NotANumber, "{:?}", c[0]); refused.push(c[0].as_str().unwrap()); }
        }
    }
    assert_eq!((read, refused.len()), (15, 34), "refused: {refused:?}");
    assert!(["NaN", "Infinity", "-Infinity", "12abc", "abc", "", " 12 ", "1_000.5", ".5", "5."].iter().all(|text| refused.contains(text)));
    for c in v["time_minus"].as_array().unwrap() {
        assert_eq!(At(c[0].as_i64().unwrap()).minus(At(c[1].as_i64().unwrap())).to_bits(), float(&c[2]).to_bits(), "{c}");
    }
}

// ---- Bot::RebalanceAccounting, Bot::TaxLots, Bot::Composition::HoldingKeys: the app's own modules, replayed ----

use deltabadger::figures::books::{Books, Fill, Ledger};
use deltabadger::figures::keys::{self, Identity};
use deltabadger::figures::lots::{self, Lot, Lots};

fn dec(v: &Value) -> Dec { Dec::parse(v.as_str().unwrap()).unwrap() }
fn opt_dec(v: &Value) -> Option<Dec> { v.as_str().map(|s| Dec::parse(s).unwrap()) }

#[test]
fn holdings_that_share_a_symbol_get_the_keys_v2_gives_them() {
    let v = vectors();
    let cases = v["holding_keys"].as_array().unwrap();
    assert_eq!(cases.len(), 200);
    let pairs = |list: &Value| -> Vec<(Identity, String)> {
        list.as_array().unwrap().iter().map(|p| (p[0].as_i64().map_or_else(|| Identity::Text(p[0].as_str().unwrap().into()), Identity::Asset), p[1].as_str().unwrap().to_string())).collect()
    };
    let mut renamed = 0;
    for c in cases {
        let (given, want) = (pairs(&c[0]), pairs(&c[1]));
        assert_eq!(keys::call(&given).unwrap(), want, "{c}");
        if given != want { renamed += 1; }
    }
    assert!(renamed > 50, "only {renamed} cases had a clash to resolve");
    assert_eq!((keys::candidate(7, Some("POR"), Some("Portal")), keys::candidate(7, Some(" "), Some("Portal")), keys::candidate(7, None, Some(""))), ("POR".into(), "Portal".into(), "#7".into()));
}

fn lot_list(v: &Value) -> Lots { v.as_array().unwrap().iter().map(|l| Lot { amount: dec(&l[0]), cost: opt_dec(&l[1]) }).collect() }

#[test]
fn tax_lots_cost_lose_shrink_and_split_as_v2_computes_them() {
    let v = vectors();
    let cases = v["tax_lots"].as_array().unwrap();
    assert_eq!(cases.len(), 300);
    let (mut unknown, mut losses) = (0, 0);
    for c in cases {
        let list = lot_list(&c["lots"]);
        let (amount, proceeds) = (dec(&c["amount"]), dec(&c["proceeds"]));
        assert_eq!(tagged(&lots::basis(&list).unwrap()), c["basis"], "basis {c}");
        assert_eq!(tagged(&lots::units(&list).unwrap()), c["units"], "units {c}");
        assert_eq!(lots::unknown_cost(&list), c["unknown"].as_bool().unwrap(), "unknown {c}");
        assert_eq!(lots::cost_of(&list, &amount).unwrap().to_s_f(), c["cost_of"].as_str().unwrap(), "cost_of {c}");
        let loss = lots::loss_in(&list, &amount, &proceeds).unwrap();
        assert_eq!(loss, c["loss_in"].as_bool(), "loss_in {c}");
        match loss { None => unknown += 1, Some(true) => losses += 1, Some(false) => {} }
        let mut consumed = list.clone();
        lots::consume(&mut consumed, &amount).unwrap();
        assert_eq!(consumed, lot_list(&c["consumed"]), "consume {c}");
        let mut restated = list.clone();
        lots::split(&mut restated, &dec(&c["factor"])).unwrap();
        assert_eq!(restated, lot_list(&c["split"]), "split {c}");
    }
    assert!(unknown > 10 && losses > 10, "the three verdicts are all met: {unknown} unknown, {losses} losses");
}

/// D-REBALANCE-REALISES written out on its own, per asset: a rebalance sale realises what it fetched less the cost it
/// releases (the cost left behind cut at 18 places), base sold beyond the holding is money that came in, and the buy
/// leg costs the cash in flight it consumes. Every other branch as 2.x.
struct Model { assets: Vec<(String, Dec, Dec)>, cash: Dec, contributed: Dec, excess: Dec, realised_cash: Dec, realised_pnl: Dec, estimated_cash: Dec, divested: Dec }

impl Model {
    fn new() -> Model {
        let z = Dec::zero;
        Model { assets: vec![], cash: z(), contributed: z(), excess: z(), realised_cash: z(), realised_pnl: z(), estimated_cash: z(), divested: z() }
    }
    fn at(&mut self, key: &str) -> usize {
        if let Some(at) = self.assets.iter().position(|(k, ..)| k == key) { return at; }
        self.assets.push((key.into(), Dec::zero(), Dec::zero()));
        self.assets.len() - 1
    }
    /// The cost `amount` takes off the holding (with nothing held: the quote, which came in from outside).
    fn release(&mut self, key: &str, amount: &Dec, quote: &Dec, cut: bool) -> Dec {
        let at = self.at(key);
        let (_, held, invested) = self.assets[at].clone();
        let released = if held.is_positive() {
            let remaining = if cut && *amount < held { (&invested * &(&held - amount).unwrap()).unwrap().div(&held).unwrap().truncate(18).unwrap() } else {
                (&invested - &(&invested * &amount.div(&held).unwrap().min(Dec::one())).unwrap()).unwrap()
            };
            self.assets[at].2 = remaining.clone();
            (&invested - &remaining).unwrap()
        } else {
            self.contributed = (&self.contributed + quote).unwrap();
            quote.clone()
        };
        self.assets[at].1 = (&held - amount).unwrap().max(Dec::zero());
        released
    }
    /// A sale split into the units held (`cut`: the rebalance path) and the base sold beyond them.
    fn sale(&mut self, key: &str, amount: &Dec, quote: &Dec, cut: bool) {
        let at = self.at(key);
        let held = self.assets[at].1.clone();
        let owned = amount.clone().min(held.clone());
        let excess = (quote * &(amount - &owned).unwrap()).unwrap().div(amount).unwrap();
        let released = if owned.is_positive() { self.release(key, &owned, quote, cut) } else { Dec::zero() };
        self.assets[at].1 = (&held - amount).unwrap().max(Dec::zero());
        self.contributed = (&self.contributed + &excess).unwrap();
        // 2.x contributed a rebalance sale's whole quote with nothing held, and nothing with some held.
        if cut && owned.is_positive() { self.excess = (&self.excess + &excess).unwrap(); }
        self.realised_pnl = (&self.realised_pnl + &(&(quote - &released).unwrap() - &excess).unwrap()).unwrap();
    }
    fn buy(&mut self, key: &str, amount: &Dec, cost: &Dec) {
        let at = self.at(key);
        self.assets[at].1 = (&self.assets[at].1 + amount).unwrap();
        self.assets[at].2 = (&self.assets[at].2 + cost).unwrap();
    }
    fn step(&mut self, fill: Option<Fill>, key: &str, amount: &Dec, quote: &Dec) {
        let add = |a: &Dec, b: &Dec| (a + b).unwrap();
        match fill {
            None => { self.release(key, amount, quote, false); self.estimated_cash = add(&self.estimated_cash, quote); }
            Some(Fill::RebalanceSell) => { self.sale(key, amount, quote, true); self.cash = add(&self.cash, quote); }
            Some(Fill::RegularSell) => { self.sale(key, amount, quote, false); self.divested = add(&self.divested, quote); }
            Some(Fill::LiquidationSell) => {
                let released = self.release(key, amount, quote, false);
                self.realised_cash = add(&self.realised_cash, quote);
                self.realised_pnl = add(&self.realised_pnl, &(quote - &released).unwrap());
            }
            Some(Fill::RebalanceBuy) => {
                let moved = if self.cash.is_positive() { quote.clone().min(self.cash.clone()) } else { Dec::zero() };
                self.cash = (&self.cash - quote).unwrap().max(Dec::zero());
                self.buy(key, amount, &moved);
            }
            Some(Fill::RegularBuy) => {
                let from_flight = if self.cash.is_positive() { quote.clone().min(self.cash.clone()) } else { Dec::zero() };
                self.cash = (&self.cash - &from_flight).unwrap();
                self.contributed = add(&self.contributed, &(quote - &from_flight).unwrap());
                self.buy(key, amount, quote);
            }
            Some(Fill::RedeployBuy) => {
                let from_realised = quote.clone().min(self.realised_cash.clone());
                self.realised_cash = (&self.realised_cash - &from_realised).unwrap();
                self.contributed = add(&self.contributed, &(quote - &from_realised).unwrap());
                self.buy(key, amount, quote);
            }
        }
    }
}

#[test]
fn every_kind_of_fill_moves_the_books_as_v2_moves_them() {
    let v = vectors();
    let histories = v["books"].as_array().unwrap();
    assert_eq!(histories.len(), 250);
    let mut branches = std::collections::BTreeMap::new();
    let mut diverging = 0;
    for steps in histories {
        let (mut ledger, mut books, mut model) = (Ledger::default(), Books::default(), Model::new());
        let rebalance_sale = steps.as_array().unwrap().iter().any(|step| step[5] != true && Fill::of(step[0] == "sell", step[1].as_str().unwrap()) == Fill::RebalanceSell);
        let mut diverged = false;
        for (i, step) in steps.as_array().unwrap().iter().enumerate() {
            let (sell, kind, key) = (step[0] == "sell", step[1].as_str().unwrap(), step[2].as_str().unwrap());
            let (amount, quote) = (Num::Dec(dec(&step[3])), Num::Dec(dec(&step[4])));
            let (branch, fill) = if step[5] == true {
                books.unpriced_sell(&mut ledger, key, &amount, &quote).unwrap();
                ("unpriced_sell", None)
            } else {
                let fill = Fill::of(sell, kind);
                books.apply(&mut ledger, fill, key, &amount, &quote).unwrap();
                (match fill {
                    Fill::RebalanceSell => "sell", Fill::LiquidationSell => "liquidation_sell", Fill::RegularSell => "regular_sell",
                    Fill::RebalanceBuy => "rebalance_buy", Fill::RedeployBuy => "redeploy_buy", Fill::RegularBuy => "regular_buy",
                }, Some(fill))
            };
            model.step(fill, key, &dec(&step[3]), &dec(&step[4]));
            assert_eq!(branch, step[6].as_str().unwrap(), "step {i} of {steps}");
            *branches.entry(branch).or_insert(0) += 1;
            // The new rule, as the model has it: every sum and every holding.
            let d = |n: &Num| n.to_d().unwrap();
            let sums = [&books.cash, &books.contributed, &books.realised_cash, &books.realised_pnl, &books.estimated_cash, &books.divested].map(d);
            assert_eq!(sums, [&model.cash, &model.contributed, &model.realised_cash, &model.realised_pnl, &model.estimated_cash, &model.divested].map(Dec::clone), "books after step {i}: {step}");
            let holdings: Vec<(String, Dec, Dec)> = ledger.0.iter().map(|(k, e)| (k.clone(), d(&e.amount), d(&e.invested))).collect();
            assert_eq!(holdings, model.assets, "ledger after step {i}: {step}");
            // What the divergence leaves alone is 2.x's to the tag: the money in flight and waiting, and the units.
            assert_eq!(tagged(&books.uninvested_cash().unwrap()), step[7], "uninvested cash after step {i}: {step}");
            for (field, n) in [("cash", &books.cash), ("realised_cash", &books.realised_cash), ("estimated_cash", &books.estimated_cash), ("divested", &books.divested)] {
                assert_eq!(tagged(n), step[8][field], "{field} after step {i}: {step}");
            }
            let v2_contributed = num(&step[8]["contributed"]).to_d().unwrap();
            if model.excess.is_zero() { assert_eq!(tagged(&books.contributed), step[8]["contributed"], "contributed after step {i}: {step}"); }
            else { assert_eq!(d(&books.contributed), (&v2_contributed + &model.excess).unwrap(), "contributed after step {i}: {step}"); }
            let units: Vec<Value> = ledger.0.iter().map(|(key, entry)| serde_json::json!([key, tagged(&entry.amount)])).collect();
            assert_eq!(Value::Array(units), Value::Array(step[9].as_array().unwrap().iter().map(|e| serde_json::json!([e[0], e[1]])).collect()), "units after step {i}: {step}");
            // Each cost in 2.x's kind (an Integer zero stays one, a decimal one stays decimal).
            let kind = |v: &Value| v.as_object().unwrap().keys().next().unwrap().clone();
            let costs: Vec<String> = ledger.0.iter().map(|(_, entry)| kind(&tagged(&entry.invested))).collect();
            assert_eq!(costs, step[9].as_array().unwrap().iter().map(|e| kind(&e[2])).collect::<Vec<_>>(), "cost kinds after step {i}: {step}");
            let entries: Vec<Value> = ledger.0.iter().map(|(key, entry)| serde_json::json!([key, tagged(&entry.amount), tagged(&entry.invested)])).collect();
            let same = Value::Array(entries) == step[9] && tagged(&books.contributed) == step[8]["contributed"] && tagged(&books.realised_pnl) == step[8]["realised_pnl"];
            // Without a rebalance sale the history is 2.x's to the tag.
            assert!(rebalance_sale || same, "a history with no rebalance sale moves as 2.x after step {i}: {step}");
            diverged |= !same;
        }
        if diverged { diverging += 1; }
    }
    assert_eq!(branches.len(), 7, "every branch is met: {branches:?}");
    assert!(diverging > 0, "D-REBALANCE-REALISES moves some recorded history");
}

// ---- the walk: how a row is read, a split ratio, the profit ratio, and the pin of the 2.x being mirrored ----

use deltabadger::figures::db::Order;
use deltabadger::figures::{splits, walk};

#[test]
fn pair_partial_fills_keep_executed_quantity_and_name_unavailable_value() {
    use deltabadger::figures::{fill, FiguresError};
    let dec = |s: &str| Some(Dec::parse(s).unwrap());
    // Open and unknown rows both reach the reader with closed=false. Closed rows alone may use requested quantity.
    for closed in [false, true] {
        for sell in [false, true] {
            for quote in [None, dec("0"), dec("39")] {
                let mut row = Order {
                    id: 1, at: At(0), exchange_id: None, raw: fill::Raw::new(dec("101"), dec("1"), dec("0.4"), quote.clone()),
                    base: None, asset_id: None, sell, buy: !sell, closed, kind: "REGULAR".into(), abandoned_request: None,
                };
                let got = fill::pair_row(&row).unwrap().expect("D-PAIR-FILL-VALUE: count a confirmed partial fill");
                assert_eq!(got.quantity.to_s_f(), "0.4");
                assert_eq!(got.value.to_s_f(), if quote.as_ref().is_some_and(Dec::is_positive) { "39.0" } else { "40.4" });
                row.raw = fill::Raw::new(None, dec("1"), dec("0.4"), None);
                assert!(matches!(fill::pair_row(&row), Err(FiguresError::NotComputed(reason)) if reason == fill::VALUE_UNAVAILABLE));
                row.raw = fill::Raw::new(dec("101"), dec("1"), dec("0"), None);
                assert!(fill::pair_row(&row).unwrap().is_none(), "explicit zero execution never falls back to requested quantity");
                row.raw = fill::Raw::new(dec("101"), dec("1"), None, None);
                assert_eq!(fill::pair_row(&row).unwrap().map(|f| f.quantity.to_s_f()), closed.then(|| "1.0".into()));
                row.raw = fill::Raw::new(dec("101"), None, dec("0.4"), None);
                assert_eq!(fill::pair_row(&row).unwrap().unwrap().value.to_s_f(), "40.4");
            }
        }
    }
}

#[test]
fn an_order_row_is_read_as_filled_only_when_it_is_closed() {
    let v = vectors();
    let cases = v["confirmed_exec_amounts"].as_array().unwrap();
    assert_eq!(cases.len(), 216);
    for c in cases {
        let order = Order {
            id: 1, at: At(0), exchange_id: None, raw: deltabadger::figures::fill::Raw::new(opt_dec(&c[1]),opt_dec(&c[2]),opt_dec(&c[3]),opt_dec(&c[4])),
            base: None, asset_id: None, sell: false, buy: true, closed: c[0] == "closed", kind: "REGULAR".into(), abandoned_request: None,
        };
        let quantity=opt_dec(&c[3]).or_else(||if c[0]=="closed"{opt_dec(&c[2])}else{None});
        let parsed=deltabadger::figures::fill::parse(&order);
        if let Some(quantity)=quantity.filter(Dec::is_positive){
            let value=opt_dec(&c[4]).filter(Dec::is_positive).or_else(||opt_dec(&c[1]).filter(Dec::is_positive).map(|p|(&p*&quantity).unwrap()));
            if let Some(value)=value {let fill=parsed.unwrap().unwrap();assert_eq!((fill.quantity,fill.value),(quantity,value),"{c}");}
            else{assert!(parsed.is_err(),"{c}");}
        }else{assert!(parsed.unwrap().is_none(),"{c}");}
    }
}

#[test]
fn a_split_ratio_is_read_as_v2_reads_it_or_not_at_all() {
    let v = vectors();
    let cases = v["split_factor"].as_array().unwrap();
    assert_eq!(cases.len(), 36);
    for c in cases {
        let got = splits::factor(&serde_json::json!({ "split_ratio": c[0] })).unwrap().map(|f| f.to_s_f());
        assert_eq!(got.as_deref(), c[1].as_str(), "{c}");
    }
    assert_eq!(splits::factor(&serde_json::json!({})), Ok(None));
}

#[test]
fn the_profit_ratio_is_v2s_float_or_bigdecimal_as_v2_computes_it() {
    let v = vectors();
    let cases = v["pnl"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for c in cases { assert_eq!(tagged(&walk::pnl(&num(&c[0]), &num(&c[1])).unwrap()), c[2], "{c}"); }
}

/// AccountTransaction.entry_types[:adjustment], as recorded.
#[test]
fn the_adjustment_entry_type_is_the_recorded_one() {
    assert_eq!(vectors()["account_transaction_adjustment"], deltabadger::figures::db::ADJUSTMENT, "AccountTransaction.entry_types[:adjustment]");
}

// ---- Bot::ChartSeries: the timeframe, reading a grid, thinning the buy marks, marking a chart at market ----
use deltabadger::figures::chart::{self, BuyMark};
use deltabadger::figures::walk::Chart;

#[test]
fn the_candle_timeframe_follows_the_bots_age_as_v2_picks_it() {
    let v = vectors();
    let frames = v["timeframes"].as_array().unwrap();
    assert_eq!(frames.len(), 17);
    for c in frames { assert_eq!(chart::timeframe(float(&c[0])), c[1].as_i64().unwrap(), "{c}"); }
}

fn marks(v: &Value) -> Vec<(At, Dec)> { v.as_array().unwrap().iter().map(|m| (At(m[0].as_i64().unwrap()), dec(&m[1]))).collect() }

#[test]
fn a_price_grid_is_read_between_its_marks_as_v2_reads_it() {
    let v = vectors();
    let cases = v["grid_price"].as_array().unwrap();
    assert_eq!(cases.len(), 120);
    let (mut asked, mut read, mut between) = (0, 0, 0);
    for c in cases {
        let grid = marks(&c[0]);
        for q in c[1].as_array().unwrap() {
            let at = At(q[0].as_i64().unwrap());
            let got = chart::grid_price(&grid, at).unwrap().map(|p| p.to_s_f());
            assert_eq!(got.as_deref(), q[1].as_str(), "{q} in {}", c[0]);
            asked += 1;
            if got.is_some() { read += 1; }
            if got.is_some() && !grid.iter().any(|m| m.0 == at) { between += 1; }
        }
    }
    assert!(read > 150 && between > 60 && asked - read > 100, "{asked} asked, {read} read, {between} between two marks");
}

#[test]
fn buy_marks_are_thinned_and_summed_as_v2_thins_them() {
    let v = vectors();
    let cases = v["thinned_marks"].as_array().unwrap();
    assert_eq!(cases.len(), 11);
    let list = |v: &Value| -> Vec<BuyMark> {
        v.as_array().unwrap().iter().map(|m| BuyMark { at: At(m[0].as_i64().unwrap()), key: Some(m[1].as_str().unwrap().into()), amount: dec(&m[2]), quote: dec(&m[3]), fills: m[4].as_i64().unwrap() }).collect()
    };
    let mut thinned = 0;
    for c in cases {
        let (given, want) = (list(&c[0]), list(&c[1]));
        if want.len() < given.len() { thinned += 1; }
        assert_eq!(chart::thinned_marks(given).unwrap(), want, "{} marks", c[0].as_array().unwrap().len());
    }
    assert_eq!(thinned, 6, "six histories are long enough to thin");
}

#[test]
fn a_chart_is_marked_at_market_point_for_point_as_v2_marks_it() {
    let v = vectors();
    let cases = v["marked_at_market"].as_array().unwrap();
    assert_eq!(cases.len(), 60);
    let rows = |v: &Value| -> Vec<Vec<(String, Num)>> {
        v.as_array().unwrap().iter().map(|row| row.as_array().unwrap().iter().map(|p| (p[0].as_str().unwrap().to_string(), num(&p[1]))).collect()).collect()
    };
    let nums = |v: &Value| -> Vec<Num> { v.as_array().unwrap().iter().map(num).collect() };
    let grids = |v: &Value| -> chart::Grids { v.as_array().unwrap().iter().map(|g| (g[0].as_str().unwrap().to_string(), marks(&g[1]))).collect() };
    let (mut kept, mut dropped, mut unpriced) = (0, 0, 0);
    for c in cases {
        let given = Chart {
            labels: c["labels"].as_array().unwrap().iter().map(|t| At(t.as_i64().unwrap())).collect(), value: nums(&c["values"]), invested: nums(&c["invested"]),
            extra: rows(&c["extra"]), invested_by: rows(&c["cost"]), cash: nums(&c["cash"]), prices: None, assets: None,
        };
        let priceable: Vec<String> = c["priceable"].as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_string()).collect();
        let got = chart::marked_at_market(&given, &grids(&c["grids"]), &grids(&c["display"]), &priceable, true).unwrap();
        let out = serde_json::json!({
            "labels": got.labels.iter().map(|at| at.0).collect::<Vec<_>>(),
            "values": got.value.iter().map(tagged).collect::<Vec<_>>(),
            "invested": got.invested.iter().map(tagged).collect::<Vec<_>>(),
            "prices": got.prices.iter().flatten().map(|(key, serie)| serde_json::json!([key, serie.iter().map(|p| p.as_ref().map(|p| p.to_d().unwrap().to_s_f())).collect::<Vec<_>>()])).collect::<Vec<_>>(),
            "assets": got.assets.iter().flatten().map(|(key, serie)| serde_json::json!([key, serie.value.iter().map(|v| v.as_ref().map(tagged)).collect::<Vec<_>>(), serie.invested.iter().map(tagged).collect::<Vec<_>>()])).collect::<Vec<_>>(),
        });
        assert_eq!(out, c["out"], "{}", c);
        assert_eq!((&got.extra, &got.invested_by, &got.cash), (&given.extra, &given.invested_by, &given.cash), "the walk's own rows are carried unchanged");
        kept += got.labels.len();
        dropped += c["grids"].as_array().unwrap().iter().flat_map(|g| g[1].as_array().unwrap()).count();
        unpriced += got.assets.iter().flatten().flat_map(|(_, serie)| &serie.value).filter(|v| v.is_none()).count();
    }
    assert!(kept > 200 && dropped > kept / 2 && unpriced > 20, "{kept} points kept of {dropped} grid marks, {unpriced} left on their fill mark");
}

// ---- User::PnlHistory: the account's history ----

use deltabadger::figures::totals;

fn bits(f: f64) -> String { format!("{:016x}", f.to_bits()) }

#[test]
fn the_accounts_history_is_resampled_column_for_column_as_v2_resamples_it() {
    let v = vectors();
    let cases = v["pnl_history"].as_array().unwrap();
    assert_eq!(cases.len(), 53);
    let mut drawn = 0;
    for c in cases {
        let tracks: Vec<totals::Track> = c[0].as_array().unwrap().iter().map(|track| track.as_array().unwrap().iter().map(|r| (At(r[0].as_i64().unwrap()), dec(&r[1]), dec(&r[2]))).collect()).collect();
        let got = totals::merge(&tracks).unwrap().map(|h| serde_json::json!({
            "percent": h.percent.iter().map(|f| bits(*f)).collect::<Vec<_>>(), "profit_usd": h.profit_usd.iter().map(|f| bits(*f)).collect::<Vec<_>>(),
            "at": h.at, "days": bits(h.days),
        }));
        if got.is_some() { drawn += 1; }
        assert_eq!(got.unwrap_or(Value::Null), c[1], "{}", c[0]);
    }
    assert_eq!(drawn, 46, "the rest have nothing to draw: one reading, or none");
    assert!(cases.iter().any(|c| c[1]["at"].as_array().is_some_and(|at| at.len() == totals::MAX_POINTS)), "one history is long enough to be capped");
}

/// The totals are of the whole account or of nothing: at their own API, not only through the harness. A bot that
/// has traded and brought no figures, or whose figures this library does not compute, leaves no number behind.
#[test]
fn the_totals_are_of_every_bot_of_the_account_or_not_computed() {
    use deltabadger::figures::market::{Failure, Fetch, MarketData, Member, Quoted, Venue};
    use deltabadger::figures::totals::{Part, Rates};
    use deltabadger::figures::{Absent, FiguresError};
    /// Bots quoted in USD need no market data; any read is a mistake.
    struct NoMarket;
    impl MarketData for NoMarket {
        fn prices(&self, _: &Venue, _: &[String]) -> Fetch<Vec<(String, Member<Dec>)>> { Err(Failure::Failed("no read expected".into())) }
        fn candles(&self, _: &Venue, _: &deltabadger::figures::db::Ticker, _: At, _: i64, _: bool) -> Fetch<Vec<(At, Dec)>> { Err(Failure::Failed("no read expected".into())) }
        fn exchange_rates(&self) -> Fetch<Vec<(String, Member<Num>)>> { Err(Failure::Failed("no read expected".into())) }
        fn coin_price(&self, _: &str, _: &str) -> Fetch<Quoted> { Err(Failure::Failed("no read expected".into())) }
    }
    let c = rusqlite::Connection::open_in_memory().unwrap();
    let mut figures = walk::Metrics::empty();
    figures.total_quote_amount_invested = Num::Dec(Dec::from_i64(100));
    figures.total_amount_value_in_quote = Num::Dec(Dec::from_i64(110));
    figures.chart.labels = vec![At(1_772_461_800_000_000_000), At(1_773_000_000_000_000_000)];
    figures.chart.value = vec![Num::Dec(Dec::from_i64(100)), Num::Dec(Dec::from_i64(110))];
    figures.chart.invested = vec![Num::Dec(Dec::from_i64(100)), Num::Dec(Dec::from_i64(100))];
    fn part<'a>(bot_id: i64, figures: Result<Option<&'a walk::Metrics>, &'a Absent>) -> Part<'a> { Part { bot_id, quote: Some("USD"), traded: true, figures } }
    let all = |parts: &[Part<'_>]| (
        totals::global_pnl(&c, &NoMarket, &mut Rates::default(), parts).map(|pnl| pnl.map(|pnl| pnl.to_json().write())),
        totals::global_pnl_snapshot(&c, &NoMarket, &mut Rates::default(), parts).map(|s| (s.result.map(|pnl| pnl.to_json().write()), s.loading)),
        totals::pnl_history(&c, &NoMarket, &mut Rates::default(), parts).map(|s| (s.result.map(|h| h.profit_usd), s.loading)),
    );
    let not_computed = |result: &dyn std::fmt::Debug, reason: &str| assert_eq!(format!("{result:?}"), format!("Err(NotComputed({reason:?}))"));

    // One bot, figures and all: a total.
    let (pnl, snapshot, history) = all(&[part(1, Ok(Some(&figures)))]);
    assert_eq!(pnl.unwrap().as_deref(), Some(r#"{"percent":"0.1","profit_usd":"10.0"}"#));
    assert_eq!(snapshot.unwrap(), (Some(r#"{"percent":"0.1","profit_usd":"10.0"}"#.to_string()), false));
    assert!(history.unwrap().0.is_some_and(|profit| profit.last() == Some(&10.0)));

    // RULING-R2: no account total, currency profit, cached total or history may omit an unknown denomination.
    for quote in [None, Some(""), Some("  ")] {
        let parts = [part(1, Ok(Some(&figures))), Part { quote, ..part(2, Ok(Some(&figures))) }];
        let (pnl, snapshot, history) = all(&parts);
        for result in [&pnl as &dyn std::fmt::Debug, &snapshot, &history] { not_computed(result, "quote currency unavailable"); }
        not_computed(&totals::profit_in_usd(&c, &NoMarket, &mut Rates::default(), quote, &figures), "quote currency unavailable");
        not_computed(&totals::profit_in_usd(&c, &NoMarket, &mut Rates::default(), quote, &walk::Metrics::empty()), "quote currency unavailable");
    }

    // A second bot that has traded and brought no figures: the total is not computed, never the first bot's alone.
    // The snapshot reads it as 2.x reads a bot with nothing cached yet: loading.
    let (pnl, snapshot, history) = all(&[part(1, Ok(Some(&figures))), part(2, Ok(None))]);
    not_computed(&pnl, "bot 2 has traded and has no figures");
    assert_eq!(snapshot.unwrap(), (None, true));
    not_computed(&history, "bot 2 has traded and has no figures");

    // A bot whose figures this library does not compute: all three not computed, with its reason, wherever it stands.
    let absent = Absent::NotComputed("a value that is not a finite decimal number".into());
    for parts in [[part(1, Ok(Some(&figures))), part(2, Err(&absent))], [part(2, Err(&absent)), part(1, Ok(Some(&figures)))]] {
        let (pnl, snapshot, history) = all(&parts);
        for result in [&pnl as &dyn std::fmt::Debug, &snapshot, &history] { not_computed(result, "a value that is not a finite decimal number"); }
    }

    // A bot whose figures 2.x raised computing: the total raises it, the snapshot is loading, as in 2.x.
    let raised = Absent::Raised("Client::TransientNetworkError: refused".into());
    let (pnl, snapshot, history) = all(&[part(1, Ok(Some(&figures))), part(2, Err(&raised))]);
    assert!(matches!(pnl, Err(FiguresError::Raised(_))) && matches!(history, Err(FiguresError::Raised(_))));
    assert_eq!(snapshot.unwrap(), (None, true));

    // A bot that never traded and has no figures adds nothing, and takes nothing away.
    let untraded = Part { bot_id: 3, quote: Some("USD"), traded: false, figures: Ok(None) };
    assert_eq!(all(&[part(1, Ok(Some(&figures))), untraded]).0.unwrap().as_deref(), Some(r#"{"percent":"0.1","profit_usd":"10.0"}"#));
}
