fn main() {
    // The program must also start on a computer that has no WinFsp.
    #[cfg(all(windows, feature = "winfsp"))]
    winfsp::build::winfsp_link_delayload();
}
