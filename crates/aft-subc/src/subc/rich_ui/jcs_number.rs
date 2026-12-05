//! The number form RFC 8785 serializes JSON numbers with.
//!
//! JCS writes numbers the way ECMAScript's `Number::toString` does
//! (RFC 8785 section 3.2.2.3). Two things make that different from writing the
//! `f64` with Rust's own formatter:
//!
//! - The digits are those of the shortest decimal that reads back as the same
//!   double, and where a value sits between two candidates Rust and ECMAScript
//!   disagree on which to print: for IEEE 754 `43143ff3c1cb0959` (exactly
//!   1424953923781206.25) Rust prints `1424953923781206.3`, where JCS requires
//!   `1424953923781206.2`.
//! - The layout differs: ECMAScript writes `1e+30` where Rust writes
//!   `1e30`, and `0.000001` where Rust writes `1e-6`.
//!
//! The operation argument/reply validator in `rich_ui::schema` uses this form
//! to count decimal places consistently across runtimes. Display writes use
//! `cortexkit-role-tool-display`'s canonical serializer instead. The tests run RFC
//! 8785's published Appendix B table, which is the check the RFC itself offers
//! for a number serializer, and the differential corpus a JavaScript engine
//! produced for sixty thousand doubles across every magnitude, which is what
//! catches a spelling the RFC's two dozen rows do not cover.

pub fn canonical_number_text(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        // Both +0 and -0 serialize as "0": ECMAScript's ToString(-0) is "0"
        // and RFC 8785 keeps that form.
        return Some("0".to_string());
    }

    let magnitude = value.abs();
    let source = shortest_decimal(magnitude);
    let (mantissa, exponent) = source
        .split_once('e')
        .expect("Rust's exp formatting always carries an exponent");
    // `shortest_decimal` returns the significant digits without a trailing
    // zero, so `k` is their count and `n` says where the decimal point falls
    // (the value is 0.<digits> x 10^n).
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let n = exponent
        .parse::<i32>()
        .expect("Rust's exp formatting always writes an integer exponent")
        + 1;
    let k = digits.len() as i32;

    let body = if k <= n && n <= 21 {
        // ECMAScript case 1: an integer of up to 21 digits, no fraction.
        let mut text = digits;
        text.extend(std::iter::repeat('0').take((n - k) as usize));
        text
    } else if 0 < n && n <= 21 {
        // ECMAScript case 2: a decimal point inside the significant digits.
        let split = n as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else if -6 < n && n <= 0 {
        // ECMAScript case 3: a leading "0." then zeros then the digits.
        let mut text = String::from("0.");
        text.extend(std::iter::repeat('0').take((-n) as usize));
        text.push_str(&digits);
        text
    } else {
        // ECMAScript cases 4 and 5: one digit, optional fraction, "e", the
        // sign, and the exponent without leading zeros.
        let mut text = String::new();
        text.push_str(&digits[..1]);
        if k > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        text.push('e');
        if n - 1 >= 0 {
            text.push('+');
        }
        text.push_str(&(n - 1).to_string());
        text
    };

    Some(if value.is_sign_negative() {
        format!("-{body}")
    } else {
        body
    })
}

/// The shortest decimal form (`d.dddde<exp>`) of a positive finite double
/// that reads back as exactly that double, spelled the way ECMAScript spells
/// it.
///
/// Rust's own `{:e}` is that form for almost every value, and it is what the
/// search below settles on wherever no shorter spelling reads back. Where it
/// is not, the value sits between two decimals of the same length: Rust then
/// prints one of them, ECMAScript the nearer one rounded half to even
/// (`1424953923781206.2` for exactly ...206.25). Trying the lengths around
/// Rust's own form and keeping the first that reads back produces ECMAScript's
/// spelling in both cases without re-deriving its rounding.
fn shortest_decimal(value: f64) -> String {
    debug_assert!(value > 0.0 && value.is_finite());
    let shortest = format!("{:e}", value);
    let digits = shortest
        .split_once('e')
        .map(|(mantissa, _)| mantissa.chars().filter(char::is_ascii_digit).count())
        .unwrap_or(17)
        .clamp(1, 17);
    for candidate_digits in digits.saturating_sub(1)..=digits {
        if candidate_digits == 0 {
            continue;
        }
        let candidate = format!("{:.*e}", candidate_digits - 1, value);
        if candidate.parse::<f64>().is_ok_and(|parsed| parsed == value) {
            return candidate;
        }
    }
    shortest
}
