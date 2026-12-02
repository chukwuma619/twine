use crate::constant::MIN_TRADE_SHANNONS;
use crate::util::{AmountError, ckb_to_shannons, fiat_to_shannons, parse_decimal};

pub fn validate_new_order(
    available_ckb: &str,
    price_per_ckb: &str,
    min: &str,
    max: &str,
    fiat_currency: &str,
) -> Result<u128, AmountError> {
    if fiat_currency.trim().is_empty() {
        return Err(AmountError::Invalid("fiat_currency"));
    }
    let available = parse_decimal(available_ckb, "available_ckb")?;
    if available.is_zero() {
        return Err(AmountError::Invalid("available_ckb"));
    }
    let price = parse_decimal(price_per_ckb, "price_per_ckb")?;
    if price.is_zero() {
        return Err(AmountError::Invalid("price_per_ckb"));
    }
    let min = parse_decimal(min, "min")?;
    let max = parse_decimal(max, "max")?;
    if min.is_zero() || max < min {
        return Err(AmountError::Invalid("min"));
    }
    if min > available * price {
        return Err(AmountError::Invalid("min"));
    }
    let shannons = ckb_to_shannons(available)?;
    if shannons < MIN_TRADE_SHANNONS {
        return Err(AmountError::Invalid("Offer at least 100 CKB."));
    }
    let min_shannons = fiat_to_shannons(min, price)?;
    if min_shannons < MIN_TRADE_SHANNONS {
        return Err(AmountError::Invalid("The minimum trade is 100 CKB."));
    }
    Ok(shannons)
}

pub fn validate_take(
    fiat_amount: &str,
    min: &str,
    max: &str,
    price_per_ckb: &str,
    available_shannons: u128,
) -> Result<u128, AmountError> {
    let fiat = parse_decimal(fiat_amount, "fiat_amount")?;
    let min = parse_decimal(min, "min")?;
    let max = parse_decimal(max, "max")?;
    let price = parse_decimal(price_per_ckb, "price_per_ckb")?;
    if fiat < min || fiat > max {
        return Err(AmountError::Invalid("fiat_amount"));
    }
    let shannons = fiat_to_shannons(fiat, price)?;
    if shannons < MIN_TRADE_SHANNONS {
        return Err(AmountError::Invalid("The minimum trade is 100 CKB."));
    }
    if shannons > available_shannons {
        return Err(AmountError::Invalid("available_ckb"));
    }
    Ok(shannons)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_rejects_out_of_range_and_over_available() {
        assert_eq!(
            validate_take("50", "100", "200", "10", 10_000_000_000).unwrap_err(),
            AmountError::Invalid("fiat_amount")
        );
        assert_eq!(
            validate_take("200000", "100000", "200000", "1000", 10_000_000_000).unwrap_err(),
            AmountError::Invalid("available_ckb")
        );
        assert_eq!(
            validate_take("100000", "100000", "200000", "1000", 20_000_000_000).unwrap(),
            10_000_000_000
        );
        assert_eq!(
            validate_take("50000", "1000", "200000", "1000", 20_000_000_000).unwrap_err(),
            AmountError::Invalid("The minimum trade is 100 CKB.")
        );
    }

    #[test]
    fn new_order_requires_positive_book() {
        assert!(validate_new_order("200", "1500", "150000", "300000", "USD").is_ok());
        assert!(validate_new_order("0", "1500", "150000", "300000", "USD").is_err());
        assert!(validate_new_order("200", "1500", "300000", "150000", "USD").is_err());
        assert!(validate_new_order("100", "1500", "300000", "400000", "USD").is_err());
        assert_eq!(
            validate_new_order("99", "1500", "148500", "148500", "USD").unwrap_err(),
            AmountError::Invalid("Offer at least 100 CKB.")
        );
        assert_eq!(
            validate_new_order("200", "1500", "1000", "300000", "USD").unwrap_err(),
            AmountError::Invalid("The minimum trade is 100 CKB.")
        );
    }
}
