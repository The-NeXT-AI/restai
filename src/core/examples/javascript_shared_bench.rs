//! Separate synthetic public-Filter benchmark. NOT the original moejs corpus.
#[cfg(feature = "javascript")]
mod bench {
    use restai::{
        javascript::{self, ScriptConfig},
        plugin::{Registry, RequestContext},
    };
    use serde_json::json;
    use std::{
        hint::black_box,
        path::PathBuf,
        time::{Duration, Instant},
    };
    pub fn main() {
        let args = std::env::args().collect::<Vec<_>>();
        let mode = args.get(1).map_or("inline", String::as_str);
        let seconds = args.get(2).map_or(0.5, |s| s.parse::<f64>().unwrap());
        assert!(matches!(mode, "inline" | "isolated") && seconds > 0.0);
        let root =
            PathBuf::from(std::env::var("RESTAI_SHARED_BENCH_DIR").expect("set scratch directory"));
        std::fs::create_dir_all(&root).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let input=json!({"model":"original","messages":(0..512).map(|i|json!({"role":"user","content":format!("{i}{}","x".repeat(128)),"metadata":{"index":i,"enabled":true}})).collect::<Vec<_>>()});
            for (name,body) in [
                ("unread","return {ok:true}"),
                ("read_model","return v.model"),
                ("read_one","return v.messages[0].content"),
                ("echo","return v"),
                ("edit_model","v.model='changed';return v"),
                ("wrap_subtree","return {messages:v.messages}"),
            ] {
                let file=format!("{name}.js");
                std::fs::write(root.join(&file),format!("export const hooks={{on_response(v){{{body}}}}};")).unwrap();
                let config=ScriptConfig {name:name.into(),path:file,filter:true,execution:mode.into(),context_fields:Some(vec![]),..Default::default()};
                let mut registry=Registry::builtins();javascript::install(&mut registry,&[config],&root).await.unwrap();
                let mut filters=registry.filters(&[name.into()]).unwrap();let filter=&mut filters[0];
                let mut context=RequestContext::new(1,"/synthetic-shared".into());
                let expected=match name {
                    "unread"=>json!({"ok":true}),"read_model"=>input["model"].clone(),"read_one"=>input["messages"][0]["content"].clone(),
                    "echo"=>input.clone(),"edit_model"=>{let mut v=input.clone();v["model"]=json!("changed");v},
                    _=>json!({"messages":input["messages"]}),
                };
                for _ in 0..20 {let mut value=input.clone();filter.on_response_async(&mut context,&mut value).await.unwrap();assert_eq!(value,expected);}
                let mut calls=0usize;let start=Instant::now();
                while start.elapsed()<Duration::from_secs_f64(seconds) {
                    // Include the same ownership-providing input clone in BOTH
                    // binaries, all bridge preparation, scheduling and output.
                    let mut value=input.clone();filter.on_response_async(&mut context,&mut value).await.unwrap();black_box(value);calls+=1;
                }
                let elapsed=start.elapsed().as_secs_f64();
                println!("{}",json!({"workload":"synthetic_shared_public_filter","case":name,"execution":mode,"ops":calls,"elapsed_seconds":elapsed,"mean_us":elapsed*1e6/calls as f64}));
                filter.on_ws_close_async(&context).await.unwrap();
            }
        });
    }
}
#[cfg(feature = "javascript")]
fn main() {
    bench::main()
}
#[cfg(not(feature = "javascript"))]
fn main() {
    eprintln!("enable javascript")
}
