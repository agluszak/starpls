use std::env;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let output = args.next().ok_or("expected an output directory")?;
    let descriptors = protox::compile(args, ["."])?;
    prost_build::Config::new()
        .out_dir(output)
        .compile_fds(descriptors)?;
    Ok(())
}
