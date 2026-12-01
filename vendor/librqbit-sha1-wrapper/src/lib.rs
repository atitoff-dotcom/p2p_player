use sha1::Digest;

pub trait ISha1 {
    fn new() -> Self;
    fn update(&mut self, buf: &[u8]);
    fn finish(self) -> [u8; 20];
}

pub struct Sha1(sha1::Sha1);

impl ISha1 for Sha1 {
    fn new() -> Self { Self(sha1::Sha1::new()) }
    fn update(&mut self, buf: &[u8]) { self.0.update(buf); }
    fn finish(self) -> [u8; 20] { self.0.finalize().into() }
}
