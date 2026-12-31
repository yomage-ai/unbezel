// Shared by test-only modules. Each row is an independently replayable path.
pub(super) fn check<const N: usize>(model: &str, mut run: impl FnMut([u64; N])) {
    let table = std::fs::read_to_string(std::env::var_os("USP_PIPELINE_TABLE").unwrap()).unwrap();
    let mut count = 0;
    for row in table.lines() {
        let mut fields = row.split(',');
        run(std::array::from_fn(|_| {
            fields.next().unwrap().parse().unwrap()
        }));
        assert!(fields.next().is_none(), "extra column in {model}: {row}");
        count += 1;
    }
    assert!(count > 0);
    println!("Checked {count} TLC cases for {model}");
}
