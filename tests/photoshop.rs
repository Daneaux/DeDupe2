use dedupe2::{
    hashing::{HashService, Proof},
    image_reader::{read_image, thumbnail_jpeg, PixelData},
    scanner::compare::compare_folders,
};
use std::fs;

fn resource(id: u16, data: &[u8]) -> Vec<u8> {
    let mut block = b"8BIM".to_vec();
    block.extend(id.to_be_bytes());
    block.extend([0, 0]);
    block.extend((data.len() as u32).to_be_bytes());
    block.extend(data);
    if data.len() % 2 != 0 {
        block.push(0);
    }
    block
}

fn document(large: bool, xmp: &[u8], layer: &[u8], rle: bool) -> Vec<u8> {
    let mut data = b"8BPS".to_vec();
    data.extend([0, if large { 2 } else { 1 }]);
    data.extend([0; 6]);
    data.extend(3u16.to_be_bytes());
    data.extend(1u32.to_be_bytes());
    data.extend(2u32.to_be_bytes());
    data.extend(8u16.to_be_bytes());
    data.extend(3u16.to_be_bytes());
    data.extend([0; 4]);
    let resources = [resource(1060, xmp), resource(1039, b"profile")].concat();
    data.extend((resources.len() as u32).to_be_bytes());
    data.extend(resources);
    if large {
        data.extend((layer.len() as u64).to_be_bytes());
    } else {
        data.extend((layer.len() as u32).to_be_bytes());
    }
    data.extend(layer);
    data.extend((rle as u16).to_be_bytes());
    if rle {
        for _ in 0..3 {
            if large {
                data.extend([0, 0]);
            }
            data.extend([0, 3]);
        }
        data.extend([1, 1, 2, 1, 3, 4, 1, 5, 6]);
    } else {
        data.extend([1, 2, 3, 4, 5, 6]);
    }
    data
}

#[test]
fn photoshop_hashes_preserve_layers_and_profiles_but_ignore_xmp() {
    for (large, ext) in [(false, "PSD"), (true, "psb")] {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("home");
        let b = tmp.path().join("source");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let home = a.join(format!("one.{ext}"));
        let copy = b.join(format!("renamed.{ext}"));
        let edited = b.join(format!("edited.{ext}"));
        let profile = b.join(format!("profile.{ext}"));
        let mut layers = vec![5; 70000];
        let data = document(large, b"first", &layers, false);
        fs::write(&home, &data).unwrap();
        fs::write(
            &copy,
            document(large, b"replacement metadata", &layers, false),
        )
        .unwrap();
        layers[68000] = 7;
        fs::write(&edited, document(large, b"first", &layers, false)).unwrap();
        let mut changed = data;
        let index = changed.windows(7).position(|w| w == b"profile").unwrap();
        changed[index] = 1;
        fs::write(&profile, changed).unwrap();
        let service = HashService::in_memory().unwrap();
        let cmp = compare_folders(&a, &b, &service, &|_, _| {}).unwrap();
        assert_eq!(cmp.b_only, vec![profile]);
        assert_eq!(cmp.duplicates.len(), 1);
        assert_eq!(cmp.duplicates[0].b.len(), 2);
        let original = service.full(&home).unwrap();
        let same = service.full(&copy).unwrap();
        assert_ne!(original.content.bytes, same.content.bytes);
        assert_eq!(service.prove(&original, &same).unwrap(), Proof::Same);
        assert_eq!(
            service
                .prove(&original, &service.full(&edited).unwrap())
                .unwrap(),
            Proof::Different
        );
    }
}

#[test]
fn photoshop_rgb_previews_and_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    for large in [true, false] {
        for rle in [true, false] {
            let path = tmp
                .path()
                .join(if large { "preview.psb" } else { "preview.psd" });
            let data = document(large, b"", b"", rle);
            fs::write(&path, &data).unwrap();
            assert!(matches!(read_image(&path).unwrap().data,PixelData::U8(x) if x==[1,3,5,2,4,6]));
            assert!(thumbnail_jpeg(&path).is_some());
            fs::write(&path, &data[..data.len() - 9]).unwrap();
            assert!(
                !HashService::in_memory()
                    .unwrap()
                    .shallow(&path)
                    .unwrap()
                    .record
                    .decoded
            );
        }
    }
}
