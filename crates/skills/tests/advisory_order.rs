use ailu_skills::{InMemorySkillStore, Skill, SkillStore};

const NS: &str = "skill:t:org";

fn skill(name: String, embedding: Vec<f64>) -> Skill {
    Skill {
        name,
        version: "1.0.0".to_owned(),
        namespace: NS.to_owned(),
        description: "test skill".to_owned(),
        body: String::new(),
        requires: vec![],
        allowed_tools: vec![],
        license: None,
        metadata: None,
        resources: vec![],
        embedding: Some(embedding),
        embedding_model: None,
        provenance: Default::default(),
        tombstoned: false,
    }
}

#[tokio::test]
async fn select_keeps_insertion_order_across_a_large_advisory_tie() {
    const K: usize = 64;
    let mut skills = Vec::new();
    // Interleave lower scores to force ranking, with one more top match than fits.
    for i in 0..=K {
        skills.push(skill(format!("other-{i}"), vec![0.0, 1.0]));
        skills.push(skill(format!("match-{i}"), vec![1.0, 0.0]));
    }
    let store = InMemorySkillStore::from_skills(skills);

    let selected = store.select(NS, &[], Some(&[1.0, 0.0]), K).await.unwrap();

    assert_eq!(selected.len(), K);
    for (i, skill) in selected.iter().enumerate() {
        assert_eq!(skill.name, format!("match-{i}"));
    }
}
