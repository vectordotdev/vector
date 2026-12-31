use criterion::criterion_main;

mod disk_buffer;
mod json_size;
mod log_event;

criterion_main!(log_event::benches, json_size::benches, disk_buffer::benches);
