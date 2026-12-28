use serde_json::value::RawValue;

pub const INVALID: &str =
    "ERR_MONEY_AMOUNT: use a nonnegative decimal below 10^12 with at most 8 decimal places";

// Preserve the JSON token until we have counted its decimal places.
#[derive(Clone, Copy)]
pub struct Decimal {
    pub(super) digits: u128,
    pub(super) places: u32,
}

impl Decimal {
    pub fn parse(raw: &RawValue) -> Option<Self> {
        let token = raw.get();
        if token.len() > 64 {
            return None;
        }
        let decoded: String;
        let s = if token.starts_with('"') {
            decoded = serde_json::from_str(token).ok()?;
            decoded.as_str()
        } else {
            token
        };
        let (mantissa, exp) = match s.split_once(['e', 'E']) {
            Some((m, e)) => (m, e.parse::<i16>().ok()? as i32),
            None => (s, 0),
        };
        let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.is_empty()
            || mantissa.ends_with('.')
            || !whole
                .bytes()
                .chain(frac.bytes())
                .all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let mut digits = format!("{whole}{frac}").parse::<u128>().ok()?;
        let mut scale = frac.len() as i32 - exp;
        if scale < 0 {
            digits = digits.checked_mul(10u128.checked_pow((-scale) as u32)?)?;
            scale = 0;
        }
        while scale > 0 && digits.is_multiple_of(10) {
            if digits == 0 {
                return Some(Self { digits, places: 0 });
            }
            digits /= 10;
            scale -= 1;
        }
        (scale <= 24 && digits < 10u128.pow(20)).then_some(Self {
            digits,
            places: scale as u32,
        })
    }

    pub fn amount(raw: &RawValue) -> Result<Self, &'static str> {
        Self::parse(raw)
            .filter(|d| d.places <= 8 && d.digits < 10u128.pow(12 + d.places))
            .ok_or(INVALID)
    }

    pub fn rate(raw: &RawValue) -> Option<Self> {
        Self::parse(raw).filter(|d| d.digits > 0 && d.digits < 10u128.pow(18))
    }

    pub fn convert(self, rate: Self, to: &str) -> String {
        let precision = precision(to);
        // At most 20 x 18 digits. Append zeros as text to avoid scaling overflow.
        let product = self.digits * rate.digits;
        let scale = self.places + rate.places;
        let mut out = if product == 0 {
            "0".to_string()
        } else if scale > precision {
            let divisor = 10u128.pow(scale - precision);
            ((product + divisor / 2) / divisor).to_string()
        } else {
            format!("{product}{}", "0".repeat((precision - scale) as usize))
        };
        let p = precision as usize;
        if p > 0 {
            out = format!("{out:0>width$}", width = p + 1);
            out.insert(out.len() - p, '.');
        }
        out
    }
}

pub fn precision(to: &str) -> u32 {
    digits(to).unwrap_or(2)
}
pub fn digits(to: &str) -> Option<u32> {
    Some(match to {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        "CLF" | "UYW" => 4,
        "AED" | "AFN" | "ALL" | "AMD" | "AOA" | "ARS" | "AUD" | "AWG" | "AZN" | "BAM" | "BBD"
        | "BDT" | "BMD" | "BND" | "BOB" | "BOV" | "BRL" | "BSD" | "BTN" | "BWP" | "BYN" | "BZD"
        | "CAD" | "CDF" | "CHE" | "CHF" | "CHW" | "CNY" | "COP" | "COU" | "CRC" | "CUP" | "CVE"
        | "CZK" | "DKK" | "DOP" | "DZD" | "EGP" | "ERN" | "ETB" | "EUR" | "FJD" | "FKP" | "GBP"
        | "GEL" | "GHS" | "GIP" | "GMD" | "GTQ" | "GYD" | "HKD" | "HNL" | "HTG" | "HUF" | "IDR"
        | "ILS" | "INR" | "IRR" | "JMD" | "KES" | "KGS" | "KHR" | "KPW" | "KYD" | "KZT" | "LAK"
        | "LBP" | "LKR" | "LRD" | "LSL" | "MAD" | "MDL" | "MGA" | "MKD" | "MMK" | "MNT" | "MOP"
        | "MRU" | "MUR" | "MVR" | "MWK" | "MXN" | "MXV" | "MYR" | "MZN" | "NAD" | "NGN" | "NIO"
        | "NOK" | "NPR" | "NZD" | "PAB" | "PEN" | "PGK" | "PHP" | "PKR" | "PLN" | "QAR" | "RON"
        | "RSD" | "RUB" | "SAR" | "SBD" | "SCR" | "SDG" | "SEK" | "SGD" | "SHP" | "SLE" | "SOS"
        | "SRD" | "SSP" | "STN" | "SVC" | "SYP" | "SZL" | "THB" | "TJS" | "TMT" | "TOP" | "TRY"
        | "TTD" | "TWD" | "TZS" | "UAH" | "USD" | "USN" | "UYU" | "UZS" | "VED" | "VES" | "WST"
        | "XAD" | "XAG" | "XAU" | "XBA" | "XBB" | "XBC" | "XBD" | "XCD" | "XCG" | "XDR" | "XPD"
        | "XPT" | "XSU" | "XUA" | "YER" | "ZAR" | "ZMW" | "ZWG" => 2,
        _ => return None,
    })
}
