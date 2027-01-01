#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Missing,
    Scalar,
    Grid(u32, u32),
    Unknown,
}

impl Shape {
    pub fn multiple(self) -> bool {
        !matches!(self, Self::Missing | Self::Scalar | Self::Grid(1, 1))
    }

    fn dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::Missing | Self::Scalar => Some((1, 1)),
            Self::Grid(rows, columns) => Some((rows, columns)),
            Self::Unknown => None,
        }
    }

    pub fn joined(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self.dimensions(), other.dimensions()) {
            (Some((r1, c1)), Some((r2, c2))) => Self::Grid(r1.max(r2), c1.max(c2)),
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Value {
    pub shape: Shape,
    pub reference: bool,
    pub literal: Option<f64>,
}

impl Value {
    pub const MISSING: Self = Self {
        shape: Shape::Missing,
        reference: false,
        literal: None,
    };
    pub const SCALAR: Self = Self {
        shape: Shape::Scalar,
        reference: false,
        literal: None,
    };
    pub const UNKNOWN: Self = Self {
        shape: Shape::Unknown,
        reference: true,
        literal: None,
    };

    pub fn reference(shape: Shape) -> Self {
        Self {
            shape,
            reference: true,
            literal: None,
        }
    }

    pub fn array(shape: Shape) -> Self {
        Self {
            shape,
            reference: false,
            literal: None,
        }
    }

    pub fn number(value: f64) -> Self {
        Self {
            literal: Some(value),
            ..Self::SCALAR
        }
    }

    pub fn scalar(self) -> Result<Self, ()> {
        if self.shape.multiple() {
            Err(())
        } else {
            Ok(self)
        }
    }

    pub fn operate(self, other: Self, operator: &str, sumproduct: bool) -> Result<Self, ()> {
        if self.shape.multiple() || other.shape.multiple() {
            if !sumproduct || self.shape == Shape::Unknown || other.shape == Shape::Unknown {
                return Err(());
            }
            return Ok(Self::array(self.shape.joined(other.shape)));
        }
        if let (Some(a), Some(b)) = (self.literal, other.literal) {
            let result = match operator {
                "+" => Some(a + b),
                "-" => Some(a - b),
                "*" => Some(a * b),
                "/" if b != 0.0 => Some(a / b),
                "^" => Some(a.powf(b)),
                _ => None,
            };
            if let Some(result) = result.filter(|result| result.is_finite()) {
                return Ok(Self::number(result));
            }
        }
        Ok(Self::SCALAR)
    }
}

fn scalar_args(arguments: &[Value]) -> Result<(), ()> {
    arguments
        .iter()
        .try_for_each(|argument| argument.scalar().map(|_| ()))
}

fn at(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::MISSING)
}

fn scalar_except(args: &[Value], accepts_range: impl Fn(usize) -> bool) -> Result<(), ()> {
    args.iter()
        .enumerate()
        .filter(|(index, _)| !accepts_range(*index))
        .try_for_each(|(_, arg)| arg.scalar().map(|_| ()))
}

pub(super) fn call(name: &str, builtin: bool, args: &[Value]) -> Result<Value, ()> {
    if !builtin {
        scalar_args(args)?;
        return Ok(Value::SCALAR);
    }
    match name {
        "FILTER" | "SORT" | "SORTBY" | "UNIQUE" | "SEQUENCE" | "LET" | "LAMBDA" | "BYCOL"
        | "BYROW" | "CHOOSECOLS" | "CHOOSEROWS" | "DROP" | "EXPAND" | "HSTACK" | "MAKEARRAY"
        | "MAP" | "RANDARRAY" | "SCAN" | "TAKE" | "TEXTSPLIT" | "TOCOL" | "TOROW" | "VSTACK"
        | "WRAPCOLS" | "WRAPROWS" | "ANCHORARRAY" | "FREQUENCY" | "LINEST" | "LOGEST" | "TREND"
        | "GROWTH" | "MINVERSE" | "MMULT" | "MODE.MULT" | "MUNIT" | "TRANSPOSE" | "FILTERXML"
        | "PY" | "PQSOURCE" | "COPILOT" | "STOCKHISTORY" | "GROUPBY" | "PIVOTBY" | "IMPORTCSV"
        | "IMPORTTEXT" | "REGEXEXTRACT" | "TRIMRANGE" | "REDUCE" | "SINGLE" => Err(()),
        "SUM" | "SUMPRODUCT" | "AVERAGE" | "AVERAGEA" | "AVEDEV" | "COUNT" | "COUNTA"
        | "COUNTBLANK" | "MIN" | "MAX" | "MINA" | "MAXA" | "MEDIAN" | "PRODUCT" | "SUMSQ"
        | "AND" | "OR" | "XOR" | "GEOMEAN" | "HARMEAN" | "DEVSQ" | "KURT" | "SKEW" | "SKEW.P"
        | "MODE" | "MODE.SNGL" | "STDEV" | "STDEV.S" | "STDEV.P" | "STDEVA" | "STDEVP"
        | "STDEVPA" | "VAR" | "VAR.S" | "VAR.P" | "VARA" | "VARP" | "VARPA" | "ROWS"
        | "COLUMNS" | "AREAS" | "SUMXMY2" | "SUMX2MY2" | "SUMX2PY2" | "CORREL" | "COVAR"
        | "COVARIANCE.P" | "COVARIANCE.S" | "PEARSON" | "RSQ" | "SLOPE" | "INTERCEPT" | "STEYX"
        | "CONCAT" | "NPV" | "PERCENTOF" => {
            // These are scalar reductions with range arguments. NPV's first
            // argument is a rate, not part of the list of cash flows.
            if name == "NPV" {
                at(args, 0).scalar()?;
            }
            Ok(Value::SCALAR)
        }
        "ARRAYTOTEXT" | "XNPV" | "IRR" | "XIRR" | "MIRR" => {
            scalar_except(args, |i| match name {
                "ARRAYTOTEXT" | "IRR" | "MIRR" => i == 0,
                "XIRR" => i < 2,
                _ => (1..=2).contains(&i),
            })?;
            Ok(Value::SCALAR)
        }
        "SUMIF" | "AVERAGEIF" | "COUNTIF" => {
            scalar_except(args, |i| i == 0 || i == 2)?;
            Ok(Value::SCALAR)
        }
        "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => {
            scalar_except(args, |i| i == 0 || i % 2 == 1)?;
            Ok(Value::SCALAR)
        }
        "COUNTIFS" => {
            scalar_except(args, |i| i % 2 == 0)?;
            Ok(Value::SCALAR)
        }
        "VLOOKUP" | "HLOOKUP" | "MATCH" | "XMATCH" => {
            scalar_except(args, |i| i == 1)?;
            if matches!(name, "MATCH" | "XMATCH") && !vector(at(args, 1).shape) {
                return Err(());
            }
            Ok(Value::SCALAR)
        }
        "XLOOKUP" | "LOOKUP" => {
            scalar_except(args, |i| (1..=2).contains(&i))?;
            let search = at(args, 1).shape;
            let answer = at(args, 2).shape;
            if !vector(search) || !vector(answer) {
                return Err(());
            }
            if !search.multiple() && answer.multiple() {
                return Err(());
            }
            if let (Shape::Grid(rows, cols), Shape::Grid(ret_rows, ret_cols)) = (search, answer) {
                if rows > 1 && (ret_cols != 1 || ret_rows != rows)
                    || cols > 1 && (ret_rows != 1 || ret_cols != cols)
                    || rows == 1 && cols == 1 && answer.multiple()
                {
                    return Err(());
                }
            }
            Ok(Value::SCALAR)
        }
        "INDEX" => index(args),
        "OFFSET" => {
            scalar_except(args, |i| i == 0)?;
            if !at(args, 0).reference {
                return Err(());
            }
            Ok(Value::UNKNOWN)
        }
        "INDIRECT" => {
            scalar_args(args)?;
            Ok(Value::UNKNOWN)
        }
        "IF" => {
            at(args, 0).scalar()?;
            let (yes, no) = (at(args, 1), at(args, 2));
            Ok(Value {
                shape: yes.shape.joined(no.shape),
                reference: yes.reference && no.reference,
                literal: None,
            })
        }
        "IFERROR" | "IFNA" => {
            let (value, fallback) = (at(args, 0), at(args, 1));
            Ok(Value {
                shape: value.shape.joined(fallback.shape),
                reference: false,
                literal: None,
            })
        }
        "CHOOSE" => {
            at(args, 0).scalar()?;
            let shape = args
                .iter()
                .skip(1)
                .fold(Shape::Missing, |size, value| size.joined(value.shape));
            Ok(Value::array(shape))
        }
        "SUBTOTAL" | "AGGREGATE" | "TEXTJOIN" => {
            let first_range = if name == "SUBTOTAL" { 1 } else { 2 };
            scalar_except(args, |i| i >= first_range)?;
            Ok(Value::SCALAR)
        }
        "SMALL" | "LARGE" | "RANK" | "RANK.AVG" | "RANK.EQ" | "PERCENTILE" | "PERCENTILE.EXC"
        | "PERCENTILE.INC" | "QUARTILE" | "QUARTILE.EXC" | "QUARTILE.INC" => {
            let range = usize::from(name.starts_with("RANK"));
            scalar_except(args, |i| i == range)?;
            Ok(Value::SCALAR)
        }
        "GCD" | "LCM" | "MULTINOMIAL" | "MDETERM" | "CHISQ.TEST" | "CHITEST" | "F.TEST"
        | "FTEST" => Ok(Value::SCALAR),
        "WORKDAY" | "NETWORKDAYS" | "WORKDAY.INTL" | "NETWORKDAYS.INTL" | "FVSCHEDULE"
        | "SERIESSUM" => {
            // The list of holidays, rates or coefficients comes last.
            let list = match name {
                "FVSCHEDULE" => 1,
                "WORKDAY" | "NETWORKDAYS" => 2,
                _ => 3,
            };
            scalar_except(args, |i| i == list)?;
            Ok(Value::SCALAR)
        }
        "TRIMMEAN" | "PERCENTRANK" | "PERCENTRANK.INC" | "PERCENTRANK.EXC" | "Z.TEST" | "ZTEST" => {
            scalar_except(args, |i| i == 0)?;
            Ok(Value::SCALAR)
        }
        "T.TEST" | "TTEST" | "PROB" => {
            scalar_except(args, |i| i < 2)?;
            Ok(Value::SCALAR)
        }
        "FORECAST" | "FORECAST.LINEAR" => {
            scalar_except(args, |i| (1..=2).contains(&i))?;
            Ok(Value::SCALAR)
        }
        "DAVERAGE" | "DCOUNT" | "DCOUNTA" | "DGET" | "DMAX" | "DMIN" | "DPRODUCT" | "DSTDEV"
        | "DSTDEVP" | "DSUM" | "DVAR" | "DVARP" => {
            scalar_except(args, |i| i == 0 || i == 2)?;
            Ok(Value::SCALAR)
        }
        _ => {
            scalar_args(args)?;
            Ok(Value::SCALAR)
        }
    }
}

fn vector(shape: Shape) -> bool {
    matches!(
        shape,
        Shape::Missing | Shape::Scalar | Shape::Grid(1, _) | Shape::Grid(_, 1)
    )
}

fn index(args: &[Value]) -> Result<Value, ()> {
    scalar_except(args, |i| i == 0)?;
    let array = at(args, 0);
    let row = at(args, 1);
    let column = at(args, 2);
    let all = |value: Value| value.shape == Shape::Missing || value.literal == Some(0.0);
    let (rows, cols) = match array.shape.dimensions() {
        Some(size) => size,
        None if !all(row) && !all(column) => (1, 1),
        None => return Err(()),
    };
    // With two arguments Excel indexes a one-row vector by its column.
    if rows == 1 && args.len() == 2 && !all(row) {
        return Ok(Value {
            reference: array.reference,
            ..Value::SCALAR
        });
    }
    if rows > 1 && all(row) || cols > 1 && all(column) {
        return Err(());
    }
    Ok(Value {
        reference: array.reference,
        ..Value::SCALAR
    })
}
