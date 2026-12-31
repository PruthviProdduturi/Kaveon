//! SQL colors and ANSI text rendering. Keep named terminal palette entries
//! distinct from RGB, even when both would display as the same color.
use super::*;
use std::fmt::Write;

const PALETTE: [&str; 8] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
];
const RESET: &str = "\x1b[0m";
const MAX_OUTPUT: usize = 16 * 1024 * 1024;

fn invalid() -> KaveonError {
    KaveonError::InvalidFunctionArgument("invalid color or RGB component".into())
}
fn signature() -> KaveonError {
    KaveonError::FunctionNotFound("unsupported color function arguments".into())
}

#[derive(Clone, Copy)]
enum Color {
    Named(u8),
    Rgb([u8; 3]),
}
impl Color {
    fn parse(text: &str, literal: bool) -> Result<Self> {
        if let Some(i) = PALETTE
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text))
        {
            return Ok(Self::Named(i as u8));
        }
        let digits = text.strip_prefix('#').ok_or_else(invalid)?;
        let stride = if literal { 1 } else { 2 };
        if digits.len() != stride * 3 || !digits.is_ascii() {
            return Err(invalid());
        }
        let mut rgb = [0; 3];
        for (i, component) in rgb.iter_mut().enumerate() {
            let part = &digits[i * stride..(i + 1) * stride];
            if !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *component =
                u8::from_str_radix(part, 16).map_err(|_| invalid())? * if literal { 17 } else { 1 };
        }
        Ok(Self::Rgb(rgb))
    }
    fn text(self) -> String {
        match self {
            Self::Named(i) => PALETTE[i as usize].into(),
            Self::Rgb([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
    fn index(self) -> u8 {
        match self {
            Self::Named(i) => i,
            Self::Rgb([r, g, b]) => {
                let cube = |v: u8| ((u16::from(v) * 6) >> 8) as u8;
                16 + 36 * cube(r) + 6 * cube(g) + cube(b)
            }
        }
    }
    fn hsv(self) -> Result<[f32; 3]> {
        let Self::Rgb([r, g, b]) = self else {
            return Err(invalid());
        };
        let max = r.max(g).max(b);
        let diff = f32::from(max - r.min(g).min(b));
        if diff == 0.0 {
            return Ok([0., 0., f32::from(max) / 255.]);
        }
        let [dr, dg, db] = [r, g, b].map(|v| f32::from(max - v) / diff);
        let h = if max == r {
            db - dg
        } else if max == g {
            2. + dr - db
        } else {
            4. + dg - dr
        };
        Ok([
            (h / 6.).rem_euclid(1.),
            diff / f32::from(max),
            f32::from(max) / 255.,
        ])
    }
}
fn interpolate(fraction: f64, start: [f32; 3], end: [f32; 3]) -> Color {
    if fraction.is_nan() {
        return Color::Rgb([0; 3]);
    }
    let t = fraction.clamp(0., 1.);
    let [h, s, v] =
        std::array::from_fn(|i| (f64::from(start[i]) + t * f64::from(end[i] - start[i])) as f32);
    let sector = h.fract() * 6.;
    let f = sector.fract();
    let p = v * (1. - s);
    let q = v * (1. - s * f);
    let u = v * (1. - s * (1. - f));
    let values = match sector as u8 {
        0 => [v, u, p],
        1 => [q, v, p],
        2 => [p, v, u],
        3 => [p, q, v],
        4 => [u, p, v],
        _ => [v, p, q],
    };
    Color::Rgb(values.map(|x| (255. * x + 0.5) as u8))
}

fn double_text(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        }
        .into();
    }
    if v != 0. && !(0.001..1e7).contains(&v.abs()) {
        let raw = format!("{v:E}");
        if let Some((mantissa, exponent)) = raw.split_once('E')
            && !mantissa.contains('.')
        {
            return format!("{mantissa}.0E{exponent}");
        }
        raw
    } else {
        format!("{v:?}")
    }
}

fn limit() -> KaveonError {
    KaveonError::FunctionMemoryLimit("terminal rendering exceeds 16 MiB per batch".into())
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    use DataType::*;
    let types: &[DataType] = match (name, args.len()) {
        ("RGB", 3) => &[Int64, Int64, Int64],
        ("COLOR", 1) => &[Utf8],
        ("COLOR", 3) => &[Float64, Utf8, Utf8],
        ("COLOR", 5) => &[Float64, Float64, Float64, Utf8, Utf8],
        ("BAR", 2) => &[Float64, Int64],
        ("BAR", 4) => &[Float64, Int64, Utf8, Utf8],
        ("RENDER", 1) => &[Boolean],
        ("RENDER", 2) if is_integer(args[0].data_type()) => &[Int64, Utf8],
        ("RENDER", 2) if args[0].data_type().is_numeric() => &[Float64, Utf8],
        ("RENDER", 2) => &[Utf8, Utf8],
        _ => return Err(signature()),
    };
    let a = args
        .iter()
        .zip(types)
        .map(|(a, t)| {
            let ty = a.data_type();
            if ty == t {
                return Ok(a.clone());
            }
            if *ty == Null
                || matches!((ty, t), (Utf8View | LargeUtf8, Utf8))
                || (*t == Float64 && ty.is_numeric())
                || (*t == Int64 && is_integer(ty))
            {
                return Ok(compute::cast(a, t)?);
            }
            Err(signature())
        })
        .collect::<Result<Vec<_>>>()?;
    let mut out = StringBuilder::new();
    let mut bytes = 0;
    for row in 0..rows {
        if a.iter().any(|x| x.is_null(row)) {
            out.append_null();
            continue;
        }
        let int = |i: usize| {
            a[i].as_primitive::<arrow::datatypes::Int64Type>()
                .value(row)
        };
        let num = |i: usize| {
            a[i].as_primitive::<arrow::datatypes::Float64Type>()
                .value(row)
        };
        let text = |i: usize| a[i].as_string::<i32>().value(row);
        let color = |i| Color::parse(text(i), false);
        let value = match name {
            "RGB" => {
                let byte = |i| u8::try_from(int(i)).map_err(|_| invalid());
                Color::Rgb([byte(0)?, byte(1)?, byte(2)?]).text()
            }
            "COLOR" if a.len() == 1 => Color::parse(text(0), true)?.text(),
            "COLOR" => {
                let i = a.len() - 2;
                let fraction = if i == 1 {
                    num(0)
                } else {
                    (num(0) - num(1)) / (num(2) - num(1))
                };
                interpolate(fraction, color(i)?.hsv()?, color(i + 1)?.hsv()?).text()
            }
            "BAR" => {
                let width = usize::try_from(int(1).max(0)).map_err(|_| limit())?;
                let filled = (num(0).clamp(0., 1.) * width as f64) as usize;
                if width > MAX_OUTPUT - bytes || filled > (MAX_OUTPUT - bytes - width) / 13 {
                    return Err(limit());
                }
                let mut bar = String::with_capacity(width + 13 * filled + RESET.len());
                if filled > 0 {
                    let (lo, hi) = if a.len() == 4 {
                        (color(2)?, color(3)?)
                    } else {
                        (Color::Rgb([255, 0, 0]), Color::Rgb([0, 255, 0]))
                    };
                    let (lo, hi) = (lo.hsv()?, hi.hsv()?);
                    for j in 0..filled {
                        let idx = interpolate(j as f64 / (width - 1) as f64, lo, hi).index();
                        write!(bar, "\x1b[38;5;{idx}m█").unwrap();
                    }
                }
                bar.push_str(RESET);
                bar.extend(std::iter::repeat_n(' ', width - filled));
                bar
            }
            "RENDER" if a.len() == 1 => if a[0].as_boolean().value(row) {
                "\x1b[38;5;2m✓\x1b[0m"
            } else {
                "\x1b[38;5;1m✗\x1b[0m"
            }
            .to_owned(),
            "RENDER" => {
                let idx = color(1)?.index();
                let body = match types[0] {
                    Int64 => int(0).to_string(),
                    Float64 => double_text(num(0)),
                    _ => {
                        if text(0).len() > MAX_OUTPUT - bytes {
                            return Err(limit());
                        }
                        text(0).to_owned()
                    }
                };
                format!("\x1b[38;5;{idx}m{body}{RESET}")
            }
            _ => return Err(signature()),
        };
        bytes += value.len();
        if bytes > MAX_OUTPUT {
            return Err(limit());
        }
        out.append_value(value);
    }
    Ok(Arc::new(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_palette_entries_and_rgb_cube_boundaries() {
        assert_eq!(Color::parse("Red", true).unwrap().index(), 1);
        assert_eq!(Color::parse("#f00", true).unwrap().index(), 196);
        for (b, index) in [
            (0, 16),
            (42, 16),
            (43, 17),
            (85, 17),
            (86, 18),
            (128, 19),
            (171, 20),
            (214, 21),
            (255, 21),
        ] {
            assert_eq!(Color::Rgb([0, 0, b]).index(), index);
        }
        for bad in ["#ff0000", "#xx0", "purple", "#λa"] {
            assert!(Color::parse(bad, true).is_err());
        }
    }

    #[test]
    fn hue_interpolation_and_ansi_reset() {
        let red = Color::Rgb([255, 0, 0]).hsv().unwrap();
        let blue = Color::Rgb([0, 0, 255]).hsv().unwrap();
        assert_eq!(interpolate(0.5, red, blue).text(), "#00ff00");
        let args: Vec<ArrayRef> = vec![
            Arc::new(Float64Array::from(vec![Some(0.5), None])),
            Arc::new(Int64Array::from(vec![2, 2])),
        ];
        let rendered = evaluate("BAR", &args, 2).unwrap();
        assert_eq!(
            rendered.as_string::<i32>().value(0),
            "\x1b[38;5;196m█\x1b[0m "
        );
        assert!(rendered.is_null(1));
    }

    #[test]
    fn oversized_width_is_refused_before_allocation() {
        let args: Vec<ArrayRef> = vec![
            Arc::new(Float64Array::from(vec![1.])),
            Arc::new(Int64Array::from(vec![i64::MAX])),
        ];
        assert!(matches!(
            evaluate("BAR", &args, 1),
            Err(KaveonError::FunctionMemoryLimit(_))
        ));
    }
}
