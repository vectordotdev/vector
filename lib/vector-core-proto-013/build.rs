fn main() {
    println!("cargo:rerun-if-changed=../vector-core/proto/event.proto");
    prost_build::Config::new()
        .protoc_arg("--experimental_allow_proto3_optional")
        .btree_map(["."])
        .boxed(".event.Metric.value.native_histogram")
        .bytes(["raw_bytes"])
        .compile_protos(
            &["../vector-core/proto/event.proto"],
            &["../vector-core/proto", "../../proto/third-party"],
        )
        .unwrap();
}
