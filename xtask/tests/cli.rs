use std::process::Command;

#[test]
fn parse_refusals_fail_at_the_process_boundary() {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .output()
        .expect("run xtask binary");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn linux_image_plan_requires_an_image_and_explicit_memory_budget() {
    use std::ffi::OsString;
    use xtask::cli::{Task, parse};

    assert_eq!(
        parse(
            [
                "linux-image-plan",
                "reference.bzImage",
                "256",
                "console=ttyS0"
            ]
            .map(OsString::from)
        )
        .ok(),
        Some(Task::LinuxImagePlan {
            image: "reference.bzImage".into(),
            ram_mib: 256,
            command_line: "console=ttyS0".into(),
        }),
        "valid image plan"
    );
    for args in [
        &["linux-image-plan", "reference.bzImage"][..],
        &["linux-image-plan", "reference.bzImage", "0"],
        &["linux-image-plan", "reference.bzImage", "x"],
        &[
            "linux-image-plan",
            "reference.bzImage",
            "256",
            "console=ttyS0",
            "extra",
        ],
    ] {
        assert!(
            parse(args.iter().copied().map(OsString::from)).is_err(),
            "invalid {args:?}"
        );
    }
}
