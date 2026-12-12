use jorja_clipper::{
    commands,
    controller::Controller,
    settings::{Settings, Theme},
    video_server::VideoServer,
};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::Mutex;

// Helper to create an isolated test controller without touching real user config/DB
fn create_test_controller() -> (Arc<Mutex<Controller>>, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let config_path = temp_dir.path().join("config.json");
    let db_path = temp_dir.path().join("test.db");
    let clips_dir = temp_dir.path().join("clips");

    let controller = Controller::with_paths(config_path, db_path, clips_dir).unwrap();
    (Arc::new(Mutex::new(controller)), temp_dir)
}

#[tokio::test]
async fn test_get_settings_command() {
    let (controller_state, _temp_dir) = create_test_controller();

    let settings = commands::get_settings_logic(controller_state)
        .await
        .unwrap();

    assert_eq!(settings.buffer_before, 5.0);
    assert_eq!(settings.buffer_after, 5.0);
    assert_eq!(settings.clip_key, "c");
}

#[tokio::test]
async fn test_save_settings_command() {
    let (controller_state, _temp_dir) = create_test_controller();

    let new_settings = Settings {
        buffer_before: 10.0,
        buffer_after: 10.0,
        clip_key: "v".to_string(),
        output_dir: None,
        theme: Theme::Dark,
    };

    let result = commands::save_settings_logic(controller_state.clone(), new_settings).await;
    assert!(result.is_ok());

    let settings = commands::get_settings_logic(controller_state)
        .await
        .unwrap();

    assert_eq!(settings.buffer_before, 10.0);
    assert_eq!(settings.buffer_after, 10.0);
    assert_eq!(settings.clip_key, "v");
}

#[tokio::test]
async fn test_get_clips_command() {
    let (controller_state, temp_dir) = create_test_controller();

    let video_path = temp_dir.path().join("test_video.mp4");
    std::fs::write(&video_path, "fake video content").unwrap();

    let clip1_path = temp_dir.path().join("clip1.mp4");
    let clip2_path = temp_dir.path().join("clip2.mp4");
    std::fs::write(&clip1_path, "clip 1 content").unwrap();
    std::fs::write(&clip2_path, "clip 2 content").unwrap();

    {
        let mut ctrl = controller_state.lock().await;
        ctrl.current_video = Some(video_path.clone());
        ctrl.store
            .add_clip(
                video_path.to_str().unwrap(),
                clip1_path.to_str().unwrap(),
                10.0,
                20.0,
            )
            .unwrap();
        ctrl.store
            .add_clip(
                video_path.to_str().unwrap(),
                clip2_path.to_str().unwrap(),
                30.0,
                40.0,
            )
            .unwrap();
    }

    let clips = commands::get_clips_logic(controller_state).await.unwrap();
    assert_eq!(clips.len(), 2);
}

#[tokio::test]
async fn test_delete_clip_command() {
    let (controller_state, temp_dir) = create_test_controller();

    let video_path = temp_dir.path().join("test_video.mp4");
    std::fs::write(&video_path, "fake video content").unwrap();

    let clip_path = temp_dir.path().join("clip1.mp4");
    std::fs::write(&clip_path, "fake clip content").unwrap();

    let clip_id = {
        let mut ctrl = controller_state.lock().await;
        ctrl.current_video = Some(video_path.clone());
        let clip = ctrl
            .store
            .add_clip(
                video_path.to_str().unwrap(),
                clip_path.to_str().unwrap(),
                10.0,
                20.0,
            )
            .unwrap();
        clip.id
    };

    let result = commands::delete_clip_logic(controller_state, clip_id).await;
    assert!(result.is_ok());
    assert!(!clip_path.exists());
}

#[tokio::test]
async fn test_start_video_server_command() {
    let (controller_state, temp_dir) = create_test_controller();
    let server = Arc::new(Mutex::new(VideoServer::new()));
    let video_path = temp_dir.path().join("test_video.mp4");
    std::fs::write(&video_path, "fake video content").unwrap();

    {
        let mut ctrl = controller_state.lock().await;
        ctrl.last_play_path = Some(video_path.clone());
    }

    let url = commands::start_video_server_logic(controller_state, server.clone())
        .await
        .unwrap();
    assert!(url.starts_with("http://127.0.0.1:"));
    assert!(url.contains("/video?v="));

    let port = {
        let mut srv = server.lock().await;
        srv.start(video_path).unwrap()
    };

    assert!(port > 0);
}

#[tokio::test]
async fn test_controller_initialization() {
    let (controller_state, _temp_dir) = create_test_controller();

    let ctrl = controller_state.lock().await;
    assert_eq!(ctrl.clip_count, 0);
    assert!(!ctrl.is_clipping());
    assert!(ctrl.current_video.is_none());
}

#[tokio::test]
async fn test_multiple_clips_workflow() {
    let (controller_state, temp_dir) = create_test_controller();

    let video_path = temp_dir.path().join("video.mp4");
    std::fs::write(&video_path, "video content").unwrap();

    {
        let mut ctrl = controller_state.lock().await;
        ctrl.current_video = Some(video_path.clone());

        for i in 0..5 {
            let clip_path = temp_dir.path().join(format!("clip_{}.mp4", i));
            std::fs::write(&clip_path, format!("clip {} content", i)).unwrap();

            ctrl.store
                .add_clip(
                    video_path.to_str().unwrap(),
                    clip_path.to_str().unwrap(),
                    i as f64 * 10.0,
                    i as f64 * 10.0 + 5.0,
                )
                .unwrap();
        }
    }

    let clips = commands::get_clips_logic(controller_state.clone())
        .await
        .unwrap();
    assert_eq!(clips.len(), 5);

    let clip_to_delete = &clips[2];
    let result = commands::delete_clip_logic(controller_state.clone(), clip_to_delete.id).await;
    assert!(result.is_ok());

    let remaining_clips = commands::get_clips_logic(controller_state).await.unwrap();
    assert_eq!(remaining_clips.len(), 4);
}
