//! Bit-exact differential test of the SQL math functions against the real
//! `sqlite3` CLI (which calls the host libm). SQLite renders reals with 17
//! significant digits, so every last-bit difference is visible; this compares
//! the raw IEEE-754 bits via `hex(ieee754_to_blob(...))`.
//!
//! The arguments were chosen so the exact result lies well inside a rounding
//! interval (within ~0.2 ulp of a double), so every reasonable libm build —
//! glibc with or without FMA contraction, fdlibm- or CORE-MATH-based
//! variants — returns the same bits, while a sloppy implementation (e.g. a
//! Taylor series that is off by an ulp) does not. Arguments are mostly given
//! as exact bit patterns through `ieee754_from_blob`, so decimal parsing plays
//! no part.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, sql: &str) -> String {
    let o = Command::new(bin).arg(":memory:").arg(sql).output().unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

const EXPRS: &[&str] = &[
    "atan(0.5)",
    "sin(1)",
    "sin(2)",
    "sin(0.5)",
    "sin(100)",
    "sin(ieee754_from_blob(x'61C2B95126FBEC55'))",
    "sin(ieee754_from_blob(x'C0430C0D5BB3BCF5'))",
    "sin(ieee754_from_blob(x'694C761B028B69E2'))",
    "sin(ieee754_from_blob(x'BFFD6DBA74E580E7'))",
    "sin(ieee754_from_blob(x'3FF2D96648E74EF4'))",
    "sin(ieee754_from_blob(x'C06B61041727EF93'))",
    "sin(ieee754_from_blob(x'3FFD1D3351C6293C'))",
    "sin(ieee754_from_blob(x'BFDE553FB8A0AF88'))",
    "cos(10)",
    "cos(ieee754_from_blob(x'4011524300AEDFE6'))",
    "cos(ieee754_from_blob(x'487B4CE7BEE9457C'))",
    "cos(ieee754_from_blob(x'74231FBA004FB539'))",
    "cos(ieee754_from_blob(x'4006C01CFCBF975E'))",
    "cos(ieee754_from_blob(x'40C1A47B23C587CE'))",
    "cos(ieee754_from_blob(x'404CE1BEFF57B428'))",
    "cos(ieee754_from_blob(x'4D13BCFC20AA631F'))",
    "cos(ieee754_from_blob(x'C00477CE5C3439C2'))",
    "tan(ieee754_from_blob(x'C041241A9BA0E428'))",
    "tan(ieee754_from_blob(x'3F08AAA968266965'))",
    "tan(ieee754_from_blob(x'4053ECAC53EE0400'))",
    "tan(ieee754_from_blob(x'3EC543A6985E6311'))",
    "tan(ieee754_from_blob(x'3FA41EB5E866E45C'))",
    "tan(ieee754_from_blob(x'3F14B3893A311F03'))",
    "tan(ieee754_from_blob(x'BFED17B855D0631D'))",
    "tan(ieee754_from_blob(x'401C8EED2F472380'))",
    "atan(-3)",
    "atan(ieee754_from_blob(x'C0F3B35CB7E6FFB1'))",
    "atan(ieee754_from_blob(x'C0E2593FCA708AFB'))",
    "atan(ieee754_from_blob(x'BFF6B68A4F47BE9E'))",
    "atan(ieee754_from_blob(x'3FEAE1025C9CC6E0'))",
    "atan(ieee754_from_blob(x'BFF7F72AF0FFCB7F'))",
    "atan(ieee754_from_blob(x'BFD9AD6C4A9FECC8'))",
    "atan(ieee754_from_blob(x'BFF9FDE3DFF72EC8'))",
    "atan(ieee754_from_blob(x'3FE8E13FE333EC80'))",
    "asin(0.25)",
    "asin(-0.9)",
    "asin(0.1)",
    "asin(ieee754_from_blob(x'3FDF5E0024F5CB9B'))",
    "asin(ieee754_from_blob(x'3FEFFFFFF2EB8763'))",
    "asin(ieee754_from_blob(x'3FEFFFFFFFFCB1B6'))",
    "asin(ieee754_from_blob(x'3FEFFFFFFFF500F2'))",
    "asin(ieee754_from_blob(x'3FEFFFEF5BA61CAE'))",
    "asin(ieee754_from_blob(x'3E6A4857415FC319'))",
    "asin(ieee754_from_blob(x'3E95A84336EA4CBA'))",
    "asin(ieee754_from_blob(x'3FEFFFFDA4324056'))",
    "acos(0.25)",
    "acos(0.1)",
    "acos(ieee754_from_blob(x'BFEFFFFFFFF9AE19'))",
    "acos(ieee754_from_blob(x'BFEFFF34BACD7EB2'))",
    "acos(ieee754_from_blob(x'3FE5395557BBDEDC'))",
    "acos(ieee754_from_blob(x'3FEFE1DD2562880A'))",
    "acos(ieee754_from_blob(x'3FEFFFFFFFE9CE95'))",
    "acos(ieee754_from_blob(x'BFEFFFFFFFFFB742'))",
    "acos(ieee754_from_blob(x'BFC7D418216BA050'))",
    "acos(ieee754_from_blob(x'BFEA0DDC85B39DF6'))",
    "asinh(-2)",
    "asinh(10)",
    "asinh(ieee754_from_blob(x'40F0B71BE37406EB'))",
    "asinh(ieee754_from_blob(x'BFE3AE7B93FAF9D0'))",
    "asinh(ieee754_from_blob(x'C17B161C26C4FCC2'))",
    "asinh(ieee754_from_blob(x'3FCD81F64B505C60'))",
    "asinh(ieee754_from_blob(x'3FEED87472996B38'))",
    "asinh(ieee754_from_blob(x'3FDA9A9F7E918A0A'))",
    "asinh(ieee754_from_blob(x'79B7144FB95EAED2'))",
    "asinh(ieee754_from_blob(x'420CBFB99041EB52'))",
    "acosh(ieee754_from_blob(x'3FF00000000056FC'))",
    "acosh(ieee754_from_blob(x'523EF00A865EA0B1'))",
    "acosh(ieee754_from_blob(x'3FF000000000E147'))",
    "acosh(ieee754_from_blob(x'40043E8C313853CD'))",
    "acosh(ieee754_from_blob(x'55A3F866D69EDB44'))",
    "acosh(ieee754_from_blob(x'3FF000002C3FDE26'))",
    "acosh(ieee754_from_blob(x'3FF7A7BE51D882DD'))",
    "acosh(ieee754_from_blob(x'3FFE0173B417F033'))",
    "atanh(0.9)",
    "atanh(ieee754_from_blob(x'3FEFFFFFFFFE02DC'))",
    "atanh(ieee754_from_blob(x'BFE2084D7C1E77A4'))",
    "atanh(ieee754_from_blob(x'3FEE65E862FAA6BD'))",
    "atanh(ieee754_from_blob(x'3FEED269CA282F00'))",
    "atanh(ieee754_from_blob(x'3FEFFFFFDE92C197'))",
    "atanh(ieee754_from_blob(x'3FEFF37C067E6149'))",
    "atanh(ieee754_from_blob(x'3EA1A238A31F3C4D'))",
    "atanh(ieee754_from_blob(x'BFEF5312DC038E60'))",
    "sinh(10)",
    "sinh(ieee754_from_blob(x'402092CEAF28F908'))",
    "sinh(ieee754_from_blob(x'4002FA229CD02338'))",
    "sinh(ieee754_from_blob(x'408622EAFFC638E6'))",
    "sinh(ieee754_from_blob(x'C002316182ABE127'))",
    "sinh(ieee754_from_blob(x'3F9E234A852F29B5'))",
    "sinh(ieee754_from_blob(x'3F76148BBDBEED6C'))",
    "sinh(ieee754_from_blob(x'3E9D2F0F2EAD923C'))",
    "sinh(ieee754_from_blob(x'40511D71A128F82F'))",
    "cosh(2)",
    "cosh(ieee754_from_blob(x'C0040FA572CA8151'))",
    "cosh(ieee754_from_blob(x'3FF8088118D50CC8'))",
    "cosh(ieee754_from_blob(x'C03BA289F7FF90CE'))",
    "cosh(ieee754_from_blob(x'408614FC94E22A23'))",
    "cosh(ieee754_from_blob(x'40860240C64630B3'))",
    "cosh(ieee754_from_blob(x'403384906C339CCE'))",
    "cosh(ieee754_from_blob(x'C02EA6C3149AF12A'))",
    "cosh(ieee754_from_blob(x'C01BFEBF30307210'))",
    "tanh(-2)",
    "tanh(ieee754_from_blob(x'3FE6211D3280A8C0'))",
    "tanh(ieee754_from_blob(x'C0342EE68BE8BA70'))",
    "tanh(ieee754_from_blob(x'3E724FC3B9AB78B6'))",
    "tanh(ieee754_from_blob(x'C001108E72D5A8BA'))",
    "tanh(ieee754_from_blob(x'3FCBD29E5E054F4F'))",
    "tanh(ieee754_from_blob(x'3E8B667DA33FA6DC'))",
    "tanh(ieee754_from_blob(x'C0376A15BA12203E'))",
    "tanh(ieee754_from_blob(x'3E5DA2E522179E23'))",
    "exp(ieee754_from_blob(x'408577579F845972'))",
    "exp(ieee754_from_blob(x'4085E06857C66578'))",
    "exp(ieee754_from_blob(x'BFD56EE21093B130'))",
    "exp(ieee754_from_blob(x'3FEBB3062F1E117F'))",
    "exp(ieee754_from_blob(x'405E30525A14B988'))",
    "exp(ieee754_from_blob(x'4086080BB1865F71'))",
    "exp(ieee754_from_blob(x'3FF3DB64D0E1BFFC'))",
    "exp(ieee754_from_blob(x'3FE5C85DEDA6994C'))",
    "ln(ieee754_from_blob(x'3FEF6260AA40B082'))",
    "ln(ieee754_from_blob(x'3FEEE4B9CDC7E9AE'))",
    "ln(ieee754_from_blob(x'3FF05A6344ADD858'))",
    "ln(ieee754_from_blob(x'3FEEBB8D475FB471'))",
    "ln(ieee754_from_blob(x'4007D965B8244E39'))",
    "ln(ieee754_from_blob(x'72E6371FA4D7BA08'))",
    "ln(ieee754_from_blob(x'3FEF500C179119F6'))",
    "ln(ieee754_from_blob(x'3FF019DC6C8C4245'))",
    "log10(2)",
    "log10(3)",
    "log10(0.5)",
    "log10(7)",
    "log10(ieee754_from_blob(x'3FEE8959E271D2E8'))",
    "log10(ieee754_from_blob(x'3D35E3C8AA0671F5'))",
    "log10(ieee754_from_blob(x'19FF2A4501A1A734'))",
    "log10(ieee754_from_blob(x'4D537240237A3BBD'))",
    "log10(ieee754_from_blob(x'02C38F76FAC1D767'))",
    "log10(ieee754_from_blob(x'400298DC75B36AC1'))",
    "log10(ieee754_from_blob(x'4001CA779AE01196'))",
    "log10(ieee754_from_blob(x'0D93235D38D9B4E0'))",
    "log2(7)",
    "log2(ieee754_from_blob(x'3FEF39845468C11C'))",
    "log2(ieee754_from_blob(x'3FEEB8BB59520D39'))",
    "log2(ieee754_from_blob(x'1BEA860227AD150A'))",
    "log2(ieee754_from_blob(x'3FE012E05B692681'))",
    "log2(ieee754_from_blob(x'3FEF1A2567AD3FA2'))",
    "log2(ieee754_from_blob(x'6AB3C8A0AD7803C7'))",
    "log2(ieee754_from_blob(x'5AEE730BC6E5034A'))",
    "log2(ieee754_from_blob(x'3FF048D372CF44E7'))",
    "sqrt(ieee754_from_blob(x'4010553C50065387'))",
    "sqrt(ieee754_from_blob(x'4010809B334CFB2F'))",
    "sqrt(ieee754_from_blob(x'65A4D0E558580E43'))",
    "sqrt(ieee754_from_blob(x'592B9FB6502A8533'))",
    "sqrt(ieee754_from_blob(x'3FDE24E8756BA6E8'))",
    "sqrt(ieee754_from_blob(x'0913D052438313E8'))",
    "sqrt(ieee754_from_blob(x'40124BD01B6E9601'))",
    "sqrt(ieee754_from_blob(x'4021BC8168501728'))",
    "pow(ieee754_from_blob(x'3FE0000000000000'),ieee754_from_blob(x'3FEE2EB0F3EA750C'))",
    "pow(ieee754_from_blob(x'C008000000000000'),ieee754_from_blob(x'4040800000000000'))",
    "pow(ieee754_from_blob(x'4024000000000000'),ieee754_from_blob(x'BFF18811E8ED7FCB'))",
    "pow(ieee754_from_blob(x'4000000000000000'),ieee754_from_blob(x'3FD5555555555555'))",
    "pow(ieee754_from_blob(x'4000000000000000'),ieee754_from_blob(x'C00562D03F460A40'))",
    "pow(ieee754_from_blob(x'C008000000000000'),ieee754_from_blob(x'4040000000000000'))",
    "pow(ieee754_from_blob(x'3FEFFB041EA9710F'),ieee754_from_blob(x'3FE261D4A5849418'))",
    "pow(ieee754_from_blob(x'4024000000000000'),ieee754_from_blob(x'3FF0920DF9C37FC8'))",
    "pow(ieee754_from_blob(x'3FDB26A22A72583C'),ieee754_from_blob(x'400795DB1E543E16'))",
    "pow(ieee754_from_blob(x'4024000000000000'),ieee754_from_blob(x'BFE0000000000000'))",
    "pow(ieee754_from_blob(x'4024000000000000'),ieee754_from_blob(x'BFE0000000000000'))",
    "pow(ieee754_from_blob(x'40BC09D957578811'),ieee754_from_blob(x'3FDCD0C1BB9DE2A0'))",
    "pow(ieee754_from_blob(x'4000000000000000'),ieee754_from_blob(x'4021D06CF1E6C578'))",
    "pow(ieee754_from_blob(x'3FEFFD5EFBE86CD0'),ieee754_from_blob(x'3FD5555555555555'))",
    "pow(2,0.5)",
    "pow(10,-2)",
    "pow(2.5,3.5)",
    "pow(7,1.0/3)",
    "power(3,-1.5)",
    "pow(-2,3)",
    "atan2(ieee754_from_blob(x'3FFAA0FB786F6720'),ieee754_from_blob(x'BFF9FCA22618A8F3'))",
    "atan2(ieee754_from_blob(x'BFF8F36F72CDA589'),ieee754_from_blob(x'3FDFDD4B8788687D'))",
    "atan2(ieee754_from_blob(x'3FF68B3D9D935C64'),ieee754_from_blob(x'40D88E62F643C29C'))",
    "atan2(ieee754_from_blob(x'C0D4EF6B4FA11E36'),ieee754_from_blob(x'BF8DE228A4004F91'))",
    "atan2(ieee754_from_blob(x'40038F76D2DF6EFA'),ieee754_from_blob(x'40EDE7E8CB726421'))",
    "atan2(ieee754_from_blob(x'40AD7D02D0AD3E08'),ieee754_from_blob(x'4007E781A4647D96'))",
    "atan2(ieee754_from_blob(x'BF581A3720EC47DB'),ieee754_from_blob(x'3FCECCCAF25E7790'))",
    "atan2(ieee754_from_blob(x'40001C765C091E72'),ieee754_from_blob(x'BFA02A26A0DE5A50'))",
    "atan2(ieee754_from_blob(x'403403F74C19941D'),ieee754_from_blob(x'C0E7C279FED73EB0'))",
    "atan2(ieee754_from_blob(x'BF42661F82A2542D'),ieee754_from_blob(x'3FCC01FBE39C6BC0'))",
    "atan2(ieee754_from_blob(x'4006514D34420A4C'),ieee754_from_blob(x'C073F6E62FFB6C2D'))",
    "atan2(ieee754_from_blob(x'C0079E99155908AA'),ieee754_from_blob(x'40058761775945D0'))",
    "degrees(1)",
    "degrees(0.5)",
    "radians(180)",
    "radians(1)",
    "radians(-45.5)",
    "pi()",
    "mod(7.5,2)",
    "mod(-7.5,2)",
    "mod(1e308,1e-300)",
    "mod(10,3.3)",
    "ceil(-0.5)",
    "floor(-0.0)",
    "trunc(-0.25)",
    "trunc(2.75)",
    "ceil(1.0000000000000002)",
    "log(2,8)",
    "log(3,10)",
    "log(10,2)",
    "log(100)",
    "sin(-0.0)",
    "atan(-0.0)",
    "atan2(0.0,-0.0)",
    "atan2(-0.0,-1)",
    "tanh(-0.0)",
    "exp(-745)",
    "exp(709.78)",
    "exp(-708.5)",
    "sqrt(5.740547787712544e29)",
    "pow(0,-0.5)",
    "atan(1e300)",
    "atan2(1,-1e300)",
    "acos(-1)",
    "asin(1)",
    "cosh(0)",
    "sinh(1e-300)",
];

#[test]
fn math_functions_bit_exact_with_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut sql = String::new();
    for e in EXPRS {
        let label = e.replace('\'', "''");
        sql.push_str(&format!("SELECT '{label}', hex(ieee754_to_blob({e}));\n"));
    }
    let want = run("sqlite3", &sql);
    let got = run(g, &sql);
    assert_eq!(want.lines().count(), EXPRS.len(), "sqlite3 output: {want}");
    for (w, o) in want.lines().zip(got.lines()) {
        assert_eq!(w, o, "bit mismatch (sqlite3 vs graphitesql)");
    }
    assert_eq!(want.lines().count(), got.lines().count());
}

#[test]
fn math_domain_errors_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let exprs = [
        "ln(0)",
        "ln(-1)",
        "log10(0)",
        "log2(-0.5)",
        "log(-2)",
        "log(1,10)",
        "log(2,-1)",
        "sqrt(-1)",
        "asin(1.5)",
        "acos(-2)",
        "acosh(0.5)",
        "atanh(2)",
        "pow(-8,1.0/3)",
        "mod(5,0)",
        "exp(1000)",
        "atanh(1)",
        "pow(0,-1)",
        "sinh(1000)",
    ];
    let mut sql = String::new();
    for e in exprs {
        sql.push_str(&format!("SELECT '{e}', {e} IS NULL, typeof({e});\n"));
    }
    assert_eq!(run("sqlite3", &sql), run(g, &sql));
}
