//! Bot::RebalanceAccounting: how one fill moves a composition bot's books. The ledger is what each holding
//! amounts to and cost; beside it sit the sums no holding owns: cash in flight between the two legs of a swap (its cost
//! is what it fetched), what came in from outside, liquidation proceeds waiting for a redeploy, proceeds of scheduled sales,
//! estimates for sales the venue did not price, and realised profit.
//! Every sum starts as 2.x's Integer zero and becomes a BigDecimal with the first fill that touches it.
use super::num::{Num, NumError};

#[derive(Clone, Debug, PartialEq)]
pub struct Entry { pub amount: Num, pub invested: Num }

/// `{ key => { amount:, invested: } }`, in the order the keys were first touched, as a 2.x Hash keeps them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ledger(pub Vec<(String, Entry)>);

impl Ledger {
    pub fn get(&self, key: &str) -> Option<&Entry> { self.0.iter().find(|(k, _)| k == key).map(|(_, e)| e) }
    /// `ledger[key]`: the Hash's default proc makes a zero entry for a key it has not seen, and that entry stays.
    pub fn entry(&mut self, key: &str) -> &mut Entry {
        let at = match self.0.iter().position(|(k, _)| k == key) {
            Some(at) => at,
            None => { self.0.push((key.to_string(), Entry { amount: Num::Int(0), invested: Num::Int(0) })); self.0.len() - 1 }
        };
        &mut self.0[at].1
    }
    /// Measurable#basis_share: the cost the ledger carries for `amount` of `key`, read without releasing it (and without
    /// touching the key).
    pub fn basis_share(&self, key: &str, amount: &super::dec::Dec) -> Result<Num, NumError> {
        let Some(entry) = self.get(key).filter(|entry| entry.amount.is_positive()) else { return Ok(Num::Dec(super::dec::Dec::zero())) };
        let held = entry.amount.to_d()?;
        Num::Dec(entry.invested.to_d()?).mul(&Num::min2(Num::Dec(amount.div(&held)?), Num::Int(1))?)
    }
    /// `ledger.sum { |key, entry| entry[:amount] * (prices[key] || 0) }`.
    pub fn value(&self, prices: &[(String, Num)]) -> Result<Num, NumError> {
        let mut sum = Num::Int(0);
        for (key, entry) in &self.0 {
            let price = prices.iter().find(|(k, _)| k == key).map_or(Num::Int(0), |(_, p)| p.clone());
            sum = sum.add(&entry.amount.mul(&price)?)?;
        }
        Ok(sum)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Books {
    pub cash: Num, pub contributed: Num, pub realised_cash: Num, pub realised_pnl: Num,
    pub estimated_cash: Num, pub divested: Num,
    /// A rebalance sale has been booked: from then on 2.x's flight basis was a BigDecimal, and a buy leg with nothing in
    /// flight added its decimal zero to the bought asset's cost (an Integer zero before).
    pub swapped: bool,
}

impl Default for Books {
    fn default() -> Self {
        let zero = || Num::Int(0);
        Self { cash: zero(), contributed: zero(), realised_cash: zero(), realised_pnl: zero(), estimated_cash: zero(), divested: zero(), swapped: false }
    }
}

/// transactions.side and transactions.transaction_type, as #apply_fill routes them. A row with no side is a buy,
/// and a type this code does not know is a REGULAR buy or a REBALANCE sell, as 2.x's `else` branches read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill { RebalanceSell, LiquidationSell, RegularSell, RebalanceBuy, RedeployBuy, RegularBuy }

impl Fill {
    pub fn of(sell: bool, transaction_type: &str) -> Fill {
        match (sell, transaction_type) {
            (true, "LIQUIDATION") => Fill::LiquidationSell,
            (true, "REGULAR") => Fill::RegularSell,
            (true, _) => Fill::RebalanceSell,
            (false, "REBALANCE") => Fill::RebalanceBuy,
            (false, "REDEPLOY") => Fill::RedeployBuy,
            (false, _) => Fill::RegularBuy,
        }
    }
}

impl Books {
    /// Money the bot holds and has not deployed: `cash + realised_cash + estimated_cash + divested`.
    pub fn uninvested_cash(&self) -> Result<Num, NumError> {
        self.cash.add(&self.realised_cash)?.add(&self.estimated_cash)?.add(&self.divested)
    }

    /// Takes the sold fraction's cost off the holding and hands it back. Base the bot never bought carries no cost
    /// of ours: it is valued at what it fetched, and counted as money that came in.
    /// `truncated`: the cost left behind, `invested × (held − amount) / held`, is cut toward zero at 18 places and the
    /// rest released, so a holding swapped in and out again and again does not grow digits (the rebalance sale's path
    /// only; a sale of all of it releases all of it, in 2.x's kind).
    fn release_basis(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num, truncated: bool) -> Result<Num, NumError> {
        let entry = ledger.entry(key);
        let held = entry.amount.clone();
        let released = if held.is_positive() {
            let (released, remaining) = if truncated && amount.lt(&held)? {
                let remaining = Num::Dec(entry.invested.mul(&held.sub(amount)?)?.div(&held)?.to_d()?.truncate(18)?);
                (entry.invested.sub(&remaining)?, remaining)
            } else {
                let released = entry.invested.mul(&Num::min2(amount.div(&held)?, Num::Int(1))?)?;
                (released.clone(), entry.invested.sub(&released)?)
            };
            entry.invested = remaining;
            released
        } else {
            self.contributed = self.contributed.add(quote)?;
            quote.clone()
        };
        entry.amount = Num::max2(held.sub(amount)?, Num::Int(0))?;
        Ok(released)
    }

    /// A swap's sell leg is a sale, split as a scheduled one is: the units held realise what they fetched less the cost
    /// they release, base sold beyond them is money that came in. All of it goes in flight at what it fetched, which is
    /// what the buy leg then costs (D-REBALANCE-REALISES; 2.x carried the old cost over and realised nothing).
    pub fn rebalance_sell(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let held = ledger.entry(key).amount.clone();
        let owned = Num::min2(amount.clone(), held.clone())?;
        let excess_proceeds = quote.mul(&amount.sub(&owned)?)?.div(amount)?;
        // The whole sale goes to the release, as in 2.x: past the holding it releases all of it, in 2.x's kind.
        let released = if owned.is_positive() { self.release_basis(ledger, key, amount, quote, true)? } else {
            ledger.entry(key).amount = Num::max2(held.sub(amount)?, Num::Int(0))?;
            Num::Int(0)
        };
        if excess_proceeds.is_positive() { self.contributed = self.contributed.add(&excess_proceeds)?; }
        self.realised_pnl = self.realised_pnl.add(&quote.sub(&released)?.sub(&excess_proceeds)?)?;
        self.cash = self.cash.add(quote)?;
        self.swapped = true;
        Ok(())
    }

    /// A liquidation the venue executed and did not price: the units leave, and their cost is parked as an estimate.
    pub fn unpriced_sell(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        self.release_basis(ledger, key, amount, quote, false)?;
        self.estimated_cash = self.estimated_cash.add(quote)?;
        Ok(())
    }

    pub fn liquidation_sell(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let released = self.release_basis(ledger, key, amount, quote, false)?;
        self.realised_cash = self.realised_cash.add(quote)?;
        self.realised_pnl = self.realised_pnl.add(&quote.sub(&released)?)?;
        Ok(())
    }

    /// A scheduled sale. Base sold beyond what the ledger holds is valued at its own sale price.
    pub fn regular_sell(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let owned = Num::min2(amount.clone(), ledger.entry(key).amount.clone())?;
        let excess_proceeds = quote.mul(&amount.sub(&owned)?)?.div(amount)?;
        let released = if owned.is_positive() { self.release_basis(ledger, key, &owned, quote, false)? } else { Num::Int(0) };
        self.contributed = self.contributed.add(&excess_proceeds)?;
        self.divested = self.divested.add(quote)?;
        self.realised_pnl = self.realised_pnl.add(&quote.sub(&released)?.sub(&excess_proceeds)?)?;
        Ok(())
    }

    /// A swap's buy leg costs the cash in flight it consumes; with none in flight it books no cost, as 2.x (in 2.x's kind).
    pub fn rebalance_buy(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let entry = ledger.entry(key);
        let cash = Num::Dec(self.cash.to_d()?);
        let moved = if cash.is_positive() { Num::min2(quote.clone(), cash.clone())? } else if self.swapped { Num::Dec(super::dec::Dec::zero()) } else { Num::Int(0) };
        entry.invested = entry.invested.add(&moved)?;
        self.cash = Num::max2(cash.sub(quote)?, Num::Int(0))?;
        entry.amount = entry.amount.add(amount)?;
        Ok(())
    }

    /// A scheduled contribution: new money, except for what a half-finished swap left in flight, which it drains.
    pub fn regular_buy(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let entry = ledger.entry(key);
        let cash = Num::Dec(self.cash.to_d()?);
        let zero = || Num::Dec(super::dec::Dec::zero());
        let from_flight = if cash.is_positive() {
            let from_flight = Num::min2(cash.clone(), quote.clone())?;
            self.cash = self.cash.sub(&from_flight)?;
            from_flight
        } else {
            zero()
        };
        let new_money = quote.sub(&from_flight)?;
        self.contributed = self.contributed.add(&new_money)?;
        entry.invested = entry.invested.add(&from_flight.add(&new_money)?)?;
        entry.amount = entry.amount.add(amount)?;
        Ok(())
    }

    /// Liquidation proceeds spent back into the composition; what overshoots them is a contribution.
    pub fn redeploy_buy(&mut self, ledger: &mut Ledger, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        let entry = ledger.entry(key);
        let from_realised = Num::min2(self.realised_cash.clone(), quote.clone())?;
        self.realised_cash = self.realised_cash.sub(&from_realised)?;
        let new_money = quote.sub(&from_realised)?;
        self.contributed = self.contributed.add(&new_money)?;
        entry.invested = entry.invested.add(&from_realised.add(&new_money)?)?;
        entry.amount = entry.amount.add(amount)?;
        Ok(())
    }

    /// The walk's unpriced-sell branch for a LIQUIDATION: the units leave and the basis they carried
    /// is parked as an estimate, never realised_cash. Returns it, for estimated_proceeds. (An unpriced REBALANCE sell is
    /// valued by fill::special_sell, R4.)
    pub fn unpriced_liquidation(&mut self, ledger: &mut Ledger, key: &str, amount: &super::dec::Dec) -> Result<Num, NumError> {
        let released = ledger.basis_share(key, amount)?;
        self.unpriced_sell(ledger, key, &Num::Dec(amount.clone()), &released)?;
        Ok(released)
    }

    /// #apply_fill.
    pub fn apply(&mut self, ledger: &mut Ledger, fill: Fill, key: &str, amount: &Num, quote: &Num) -> Result<(), NumError> {
        match fill {
            Fill::RebalanceSell => self.rebalance_sell(ledger, key, amount, quote),
            Fill::LiquidationSell => self.liquidation_sell(ledger, key, amount, quote),
            Fill::RegularSell => self.regular_sell(ledger, key, amount, quote),
            Fill::RebalanceBuy => self.rebalance_buy(ledger, key, amount, quote),
            Fill::RedeployBuy => self.redeploy_buy(ledger, key, amount, quote),
            Fill::RegularBuy => self.regular_buy(ledger, key, amount, quote),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::figures::dec::Dec;

    fn n(s: &str) -> Num { Num::Dec(Dec::parse(s).unwrap()) }
    fn s(x: &Num) -> String { x.to_d().unwrap().to_s_f() }
    fn invested(ledger: &Ledger, key: &str) -> String { s(&ledger.get(key).unwrap().invested) }
    /// One A bought for `cost`, then sold in a rebalance for `quote`.
    fn swapped(cost: &str, quote: &str) -> (Ledger, Books) {
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("1"), &n(cost)).unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("1"), &n(quote)).unwrap();
        (ledger, books)
    }

    #[test]
    fn a_rebalance_sale_realises_its_loss_or_gain_and_the_buy_leg_costs_what_it_paid() {
        let (mut ledger, mut books) = swapped("100", "80");
        assert_eq!((s(&books.realised_pnl), invested(&ledger, "A"), s(&books.cash)), ("-20.0".into(), "0.0".into(), "80.0".into()));
        books.rebalance_buy(&mut ledger, "B", &n("2"), &n("80")).unwrap();
        assert_eq!((invested(&ledger, "B"), s(&books.cash), s(&books.contributed)), ("80.0".into(), "0.0".into(), "100.0".into()));
        let (_, books) = swapped("100", "130");
        assert_eq!(s(&books.realised_pnl), "30.0");
        // Left in flight, the proceeds are uninvested cash.
        assert_eq!(s(&books.uninvested_cash().unwrap()), "130.0");
    }

    #[test]
    fn a_partial_buy_leaves_the_rest_in_flight_exactly_and_a_scheduled_buy_drains_it() {
        let (mut ledger, mut books) = swapped("3", "3");
        books.rebalance_buy(&mut ledger, "B", &n("1"), &n("1")).unwrap();
        assert_eq!((invested(&ledger, "B"), s(&books.cash)), ("1.0".into(), "2.0".into()));
        books.regular_buy(&mut ledger, "C", &n("1"), &n("5")).unwrap();
        assert_eq!((invested(&ledger, "C"), s(&books.cash), s(&books.contributed)), ("5.0".into(), "0.0".into(), "6.0".into()));
        // An orphan buy leg books no cost, as 2.x: after a swap, its decimal zero.
        books.rebalance_buy(&mut ledger, "D", &n("1"), &n("4")).unwrap();
        assert!(matches!(&ledger.get("D").unwrap().invested, Num::Dec(d) if d.is_zero()));
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.rebalance_buy(&mut ledger, "D", &n("1"), &n("4")).unwrap();
        assert_eq!(ledger.get("D").unwrap().invested, Num::Int(0));
    }

    #[test]
    fn base_sold_beyond_the_holding_is_money_that_came_in() {
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.rebalance_sell(&mut ledger, "A", &n("2"), &n("160")).unwrap();
        assert_eq!((s(&books.contributed), s(&books.realised_pnl), s(&books.cash)), ("160.0".into(), "0.0".into(), "160.0".into()));
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("1"), &n("100")).unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("2"), &n("160")).unwrap();
        assert_eq!((s(&books.contributed), s(&books.realised_pnl), s(&ledger.get("A").unwrap().amount)), ("180.0".into(), "-20.0".into(), "0.0".into()));
        // Fully owned, no excess: what came in stays 2.x's Integer.
        let mut books = Books::default();
        books.rebalance_sell(&mut Ledger(vec![("A".into(), Entry { amount: n("1"), invested: n("1") })]), "A", &n("1"), &n("2")).unwrap();
        assert_eq!(books.contributed, Num::Int(0));
    }

    #[test]
    fn an_unpriced_liquidation_after_a_swap_is_estimated_at_what_the_bought_asset_cost() {
        let (mut ledger, mut books) = swapped("100", "80");
        books.rebalance_buy(&mut ledger, "B", &n("2"), &n("80")).unwrap();
        let estimate = books.unpriced_liquidation(&mut ledger, "B", &Dec::parse("2").unwrap()).unwrap();
        assert_eq!((s(&estimate), s(&books.estimated_cash)), ("80.0".into(), "80.0".into()));
    }

    #[test]
    fn a_rebalance_sale_at_cost_realises_exactly_nothing() {
        // 3 units bought for 3, 2 sold for 2: the third left costs exactly 1 (2/3 is never rounded on the way).
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("3"), &n("3")).unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("2"), &n("2")).unwrap();
        assert_eq!(invested(&ledger, "A"), "1.0");
        assert!(books.realised_pnl.is_zero(), "the tile hides: {:?}", books.realised_pnl);
    }

    #[test]
    fn the_cost_a_rebalance_sale_leaves_is_cut_at_18_places() {
        // A third of a unit's cost left: cut, never rounded up, never above what it was.
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("30"), &n("1")).unwrap();
        books.regular_sell(&mut ledger, "A", &n("10"), &n("1")).unwrap();
        let old = ledger.get("A").unwrap().invested.to_d().unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("0.000000000000000001"), &n("0.000000000000000001")).unwrap();
        let left = ledger.get("A").unwrap().invested.to_d().unwrap();
        assert!(old.to_s_f().len() > 25 && left <= old);
        assert_eq!(left, old.truncate(18).unwrap());
        assert_eq!(left.to_s_f(), "0.666666666666666666");
        // Half a wei left is none: the whole wei is released, and the sale realises nothing.
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("2"), &n("0.000000000000000001")).unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("1"), &n("0.000000000000000001")).unwrap();
        assert!(ledger.get("A").unwrap().invested.is_zero() && books.realised_pnl.is_zero());
        // A full sale releases the whole balance, digits and all.
        let (mut ledger, mut books) = (Ledger::default(), Books::default());
        books.regular_buy(&mut ledger, "A", &n("3"), &n("1")).unwrap();
        books.regular_sell(&mut ledger, "A", &n("1"), &n("1")).unwrap();
        books.rebalance_sell(&mut ledger, "A", &n("2"), &n("1")).unwrap();
        // Bought for 1, sold for 2: realised 1 exactly, whatever the first sale's third rounded to.
        assert!(ledger.get("A").unwrap().invested.is_zero());
        assert_eq!(s(&books.realised_pnl), "1.0");
    }
}
