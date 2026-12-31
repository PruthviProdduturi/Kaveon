use kaveon_core::{KaveonError, Result};
use std::f64::consts::SQRT_2;

// erf(x) = sign(x) P(1/2, x^2). Use a convergent power series near
// the mean and the continued fraction for the complementary tail.
fn gaussian_erf(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 {
        return x;
    }
    if x.abs() > 40.0 {
        return x.signum();
    }
    let t = x * x;
    if t == 0.0 {
        return 0.0;
    }
    let factor = (-t + 0.5 * t.ln() - 0.5723649429247001).exp();
    let p = if t < 1.5 {
        let mut term = 2.0;
        let mut sum = term;
        for i in 1..=128 {
            term *= t / (f64::from(i) + 0.5);
            sum += term;
            if term / sum <= 1e-15 {
                break;
            }
        }
        factor * sum
    } else {
        let mut numerator = t + 0.5;
        let mut denominator = 0.0;
        let mut fraction = numerator;
        for i in 1..=256 {
            let k = f64::from(i);
            let a = t + (2.0 * k + 0.5);
            let b = k * (0.5 - k);
            denominator = 1.0 / (a + b * denominator);
            numerator = a + b / numerator;
            let change = numerator * denominator;
            fraction *= change;
            if (change - 1.0).abs() < 1e-15 {
                break;
            }
        }
        1.0 - (1.0 / fraction) * factor
    };
    p.copysign(x)
}

// Mike Giles' double-precision inverse error function approximation.
// Each polynomial approximates erf^-1(x)/x on a different subinterval
// of w = -log(1-x^2). Coefficients are in descending degree.
const CENTRAL: &[f64] = &[
    -3.64441206401782e-21,
    -1.6850591381820166e-19,
    1.28584807152564e-18,
    1.1157877678025181e-17,
    -1.333171662854621e-16,
    2.0972767875968562e-17,
    6.637638134358324e-15,
    -4.054566272975207e-14,
    -8.151934197605472e-14,
    2.6335093153082323e-12,
    -1.2975133253453532e-11,
    -5.415412054294628e-11,
    1.0512122733215323e-9,
    -4.112633980346984e-9,
    -2.9070369957882005e-8,
    4.2347877827932404e-7,
    -0.0000013654692000834679,
    -0.000013882523362786469,
    0.00018673420803405714,
    -0.000740702534166267,
    -0.006033670871430149,
    0.24015818242558962,
    1.6536545626831027,
];
const MEDIUM: &[f64] = &[
    2.2137376921775787e-9,
    9.075656193888539e-8,
    -2.7517406297064545e-7,
    1.8239629214389228e-8,
    0.0000015027403968909828,
    -0.000004013867526981546,
    0.0000029234449089955446,
    0.000012475304481671779,
    -0.000047318229009055734,
    0.00006828485145957318,
    0.000024031110387097894,
    -0.0003550375203628475,
    0.0009532893797373805,
    -0.0016882755560235047,
    0.002491442096107851,
    -0.003751208507569241,
    0.005370914553590064,
    1.0052589676941592,
    3.0838856104922208,
];
const TAIL: &[f64] = &[
    -2.7109920616438573e-11,
    -2.555641816996525e-10,
    1.5076572693500548e-9,
    -3.789465440126737e-9,
    7.61570120807834e-9,
    -1.496002662714924e-8,
    2.914795345090108e-8,
    -6.771199775845234e-8,
    2.2900482228026655e-7,
    -9.9298272942317e-7,
    0.000004526062597223154,
    -0.00001968177810553167,
    0.00007599527703001776,
    -0.00021503011930044477,
    -0.00013871931833623122,
    1.0103004648645344,
    4.849906401408584,
];

fn inverse_erf(x: f64) -> f64 {
    if x.abs() == 1.0 {
        return f64::INFINITY.copysign(x);
    }
    let w = -((1.0 - x) * (1.0 + x)).ln();
    let (variable, coefficients) = if w < 6.25 {
        (w - 3.125, CENTRAL)
    } else if w < 16.0 {
        (libm::sqrt(w) - 3.25, MEDIUM)
    } else {
        (libm::sqrt(w) - 5.0, TAIL)
    };
    let scale = coefficients.iter().fold(0.0, |acc, c| acc * variable + c);
    scale * x
}

pub(super) fn evaluate(name: &str, a: f64, b: f64, c: f64) -> Result<f64> {
    let invalid = |msg: &str| KaveonError::InvalidFunctionArgument(msg.into());
    match name {
        "NORMAL_CDF" => {
            if b.is_nan() || b <= 0.0 {
                return Err(invalid("standardDeviation must be > 0"));
            }
            Ok(0.5 * (1.0 + gaussian_erf((c - a) / (b * SQRT_2))))
        }
        "INVERSE_NORMAL_CDF" => {
            if !(c > 0.0 && c < 1.0) {
                return Err(invalid("p must be 0 < p < 1"));
            }
            if b.is_nan() || b <= 0.0 {
                return Err(invalid("sd must be > 0"));
            }
            Ok(a + b * SQRT_2 * inverse_erf(2.0 * c - 1.0))
        }
        "WILSON_INTERVAL_LOWER" | "WILSON_INTERVAL_UPPER" => {
            if a < 0.0 {
                return Err(invalid("number of successes must not be negative"));
            }
            if b <= 0.0 {
                return Err(invalid("number of trials must be positive"));
            }
            if a > b {
                return Err(invalid(
                    "number of successes must not be larger than number of trials",
                ));
            }
            if c.is_nan() || c < 0.0 {
                return Err(invalid("z-score must not be negative"));
            }
            let p = a / b;
            let z2 = c * c;
            let center = p + z2 / (2.0 * b);
            let offset = c * (p * (1.0 - p) / b + z2 / (4.0 * b * b)).sqrt();
            let numerator = if name == "WILSON_INTERVAL_LOWER" {
                center - offset
            } else {
                center + offset
            };
            Ok(numerator / (1.0 + z2 / b))
        }
        _ => Err(KaveonError::FunctionNotFound(name.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_cdf_near_mean_and_in_the_tails() {
        for (value, expected) in [
            (0.0, 0.5),
            (-1.0, 0.15865525393145702),
            (1.0, 0.841344746068543),
            (-8.0, 6.106226635438361e-16),
            (f64::NEG_INFINITY, 0.0),
            (f64::INFINITY, 1.0),
        ] {
            assert_eq!(evaluate("NORMAL_CDF", 0.0, 1.0, value).unwrap(), expected);
        }
        assert!(evaluate("NORMAL_CDF", 0.0, 1.0, f64::NAN).unwrap().is_nan());
    }

    #[test]
    fn inverse_normal_cdf_covers_all_polynomial_regions() {
        for (p, expected) in [
            (0.5, 0.0),
            (0.025, -1.959963984540054),
            (0.975, 1.959963984540054),
            (1e-6, -4.753424308828306),
            (1e-10, -6.361340889697421),
            (1e-20, f64::NEG_INFINITY),
        ] {
            assert_eq!(
                evaluate("INVERSE_NORMAL_CDF", 0.0, 1.0, p).unwrap(),
                expected
            );
        }
        assert_eq!(
            evaluate("INVERSE_NORMAL_CDF", 1.0, 2.0, 0.8).unwrap(),
            2.6832424671458286
        );
    }

    #[test]
    fn wilson_endpoints_preserve_rounding() {
        assert_eq!(
            evaluate("WILSON_INTERVAL_LOWER", 3.0, 10.0, 1.96).unwrap(),
            0.10778928748621182
        );
        assert_eq!(
            evaluate("WILSON_INTERVAL_UPPER", 3.0, 10.0, 1.96).unwrap(),
            0.6032267800204347
        );
        assert_eq!(
            evaluate("WILSON_INTERVAL_LOWER", 0.0, 10.0, 1.96).unwrap(),
            -2.0052288475052677e-17
        );
        assert_eq!(
            evaluate("WILSON_INTERVAL_UPPER", 1.0, 10.0, 0.0).unwrap(),
            0.1
        );
    }

    #[test]
    fn errors_follow_sql_argument_order() {
        for (name, a, b, c, msg) in [
            (
                "NORMAL_CDF",
                0.0,
                f64::NAN,
                0.0,
                "standardDeviation must be > 0",
            ),
            ("INVERSE_NORMAL_CDF", 0.0, 0.0, 1.0, "p must be 0 < p < 1"),
            ("INVERSE_NORMAL_CDF", 0.0, 0.0, 0.5, "sd must be > 0"),
            (
                "WILSON_INTERVAL_LOWER",
                -1.0,
                0.0,
                -1.0,
                "number of successes must not be negative",
            ),
            (
                "WILSON_INTERVAL_UPPER",
                1.0,
                0.0,
                -1.0,
                "number of trials must be positive",
            ),
            (
                "WILSON_INTERVAL_UPPER",
                3.0,
                2.0,
                0.0,
                "number of successes must not be larger than number of trials",
            ),
            (
                "WILSON_INTERVAL_LOWER",
                1.0,
                2.0,
                f64::NAN,
                "z-score must not be negative",
            ),
        ] {
            assert!(
                matches!(evaluate(name,a,b,c),Err(KaveonError::InvalidFunctionArgument(s)) if s==msg)
            );
        }
    }
}
