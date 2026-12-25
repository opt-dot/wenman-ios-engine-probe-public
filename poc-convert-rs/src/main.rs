use std::{env, path::Path};

use anyhow::{anyhow, Context, Result};
use wenman_convert_poc::{cmd_selftest, pdf_to_cbz, sevenz_to_cbz};

fn usage() {
    println!(
        r#"文漫 Rust Convert PoC

用法：
  cargo run -- pdf-to-cbz <input.pdf> <output.cbz> [dpi] [jpeg_quality]
  cargo run -- 7z-to-cbz <input.7z> <output.cbz>
  cargo run -- selftest

PDF 需要 pdfium：
  - 设置 WENMAN_PDFIUM_PATH 指向 pdfium.dll
  - 或把 pdfium.dll 放到程序目录 / 系统库路径
"#
    );
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("pdf-to-cbz") => {
            let pdf = args.get(2).ok_or_else(|| anyhow!("需要 PDF 路径"))?;
            let cbz = args.get(3).ok_or_else(|| anyhow!("需要 CBZ 路径"))?;
            let dpi: u32 = args.get(4).map(|s| s.parse().unwrap_or(150)).unwrap_or(150);
            let quality: u8 = args.get(5).map(|s| s.parse().unwrap_or(85)).unwrap_or(85);
            let count =
                pdf_to_cbz(Path::new(pdf), Path::new(cbz), dpi, quality).context("PDF 转换失败")?;
            println!("PDF -> CBZ 完成：{count} 页 -> {cbz}");
            Ok(())
        }
        Some("7z-to-cbz") => {
            let archive = args.get(2).ok_or_else(|| anyhow!("需要 7Z 路径"))?;
            let cbz = args.get(3).ok_or_else(|| anyhow!("需要 CBZ 路径"))?;
            let count = sevenz_to_cbz(Path::new(archive), Path::new(cbz)).context("7Z 转换失败")?;
            println!("7Z -> CBZ 完成：{count} 页 -> {cbz}");
            Ok(())
        }
        Some("selftest") => cmd_selftest(),
        _ => {
            usage();
            Ok(())
        }
    }
}
