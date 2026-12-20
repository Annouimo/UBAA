use super::*;
use crate::domain::spoc_classroom::ClassroomStatus;
use serde_json::json;

#[test]
fn 课堂目录区分结构错误并且只保留安全的未知状态() {
    let mut data = json!({
        "id":"1", "title":"夹具课", "teachers":[], "term_name":"夹具学期",
        "sub_list":{"2026":{"11":{"26":[{
            "id":"2","sub_title":"夹具节次","class_begin":1,"class_over":2,
            "room_name":"夹具教室","lecturer_name":"夹具教师",
            "sub_status":"6","playback_status":-12
        }]}}}
    });
    let status = parse::catalog(&data, "1")
        .unwrap()
        .sessions
        .remove(0)
        .status;
    assert_eq!(
        status,
        ClassroomStatus::Other {
            sub_status: "6".into(),
            playback_status: "-12".into()
        }
    );
    data["sub_list"]["2026"]["11"]["26"][0]["sub_status"] = json!("fixture-private");
    for (value, safe) in [
        (json!("R9Ab1234"), "R9Ab1234"),
        (json!("a-b"), "invalid"),
        (json!("012345678"), "invalid"),
        (json!("中文"), "invalid"),
        (json!(""), "invalid"),
        (json!(null), "invalid"),
        (json!({}), "invalid"),
    ] {
        data["sub_list"]["2026"]["11"]["26"][0]["playback_status"] = value;
        let status = parse::catalog(&data, "1")
            .unwrap()
            .sessions
            .remove(0)
            .status;
        assert_eq!(
            status,
            ClassroomStatus::Other {
                sub_status: "invalid".into(),
                playback_status: safe.into()
            }
        );
    }
    data["sub_list"] = json!([]);
    let error = parse::catalog(&data, "1").unwrap_err();
    assert_eq!(error.diagnostic().reason.as_deref(), Some("sub_list_shape"));
}

#[test]
fn 课堂直播使用上游下发的教师和学生流地址() {
    use crate::domain::spoc_classroom::PlaybackKind;

    for mode in [ConnectionMode::Direct, ConnectionMode::WebVpn] {
        for host in ["lmt5.buaa.edu.cn", "live.example.invalid"] {
            let student_url = format!("https://{host}/student.m3u8?auth_key=fixture");
            let student_source = if mode == ConnectionMode::WebVpn {
                crate::connection::to_webvpn_url(&student_url).unwrap()
            } else {
                student_url.clone()
            };
            let data = json!({
                "sub_status": "1", "sub_title": "夹具节次", "start_at": "1", "end_at": "2",
                "live_url": {
                    "output": {"m3u8": format!("https://{host}:443/teacher.m3u8?auth_key=fixture")},
                    "output_student": {"m3u8": student_source}
                }
            });
            let session = parse::session(&data, mode).unwrap();
            assert_eq!(session.status, ClassroomStatus::Live);
            assert_eq!(session.sources.len(), 2);
            assert_eq!(session.sources[0].kind, PlaybackKind::Teacher);
            assert_eq!(
                session.sources[0].url,
                format!("https://{host}/teacher.m3u8?auth_key=fixture")
            );
            assert_eq!(session.sources[1].kind, PlaybackKind::Student);
            assert_eq!(session.sources[1].url, student_url);
        }
    }
}

fn recording(link: &str, mode: ConnectionMode) -> Result<ClassroomSession> {
    parse::session(
        &json!({"sub_status":"6","sub_title":"课","start_at":1,"end_at":2,"video_list":{},"playurl":{"0":link}}),
        mode,
    )
}

fn slides(image: &str, thumb: &str, mode: ConnectionMode) -> Result<SlideTimeline> {
    parse::slides(
        &json!({"list":[{"content":json!({"pptimgurl":image,"pptthumb":thumb}).to_string()}]}),
        mode,
    )
}

#[test]
fn 课堂媒体和幻灯片拒绝不安全地址并返回规范地址() {
    let valid = format!("https://{RESOURCE}/12.jpg");
    let canonical = format!("HTTPS://{}:443/a/../12.jpg", RESOURCE.to_uppercase());
    let wrapped = crate::connection::to_webvpn_url(&valid).unwrap();
    for mode in [ConnectionMode::Direct, ConnectionMode::WebVpn] {
        let mut rejected = vec![
            format!("https://{RESOURCE}\\/12.jpg"),
            format!("https://user@{RESOURCE}/12.jpg"),
            format!("https://@{RESOURCE}/12.jpg"),
            format!("https://{RESOURCE}:8443/12.jpg"),
            format!("\t{valid}"),
            format!("{valid}\u{7f}"),
            format!("{valid}?x=\u{2003}"),
            wrapped.replace("/https/", "/http/"),
            wrapped.replace("/12.jpg", "\\/12.jpg"),
        ];
        if mode == ConnectionMode::Direct {
            rejected.push(wrapped.clone());
        }
        for link in rejected {
            assert!(recording(&link, mode).is_err(), "{link:?}");
            assert!(slides(&link, &valid, mode).is_err());
            assert!(slides(&valid, &link, mode).is_err());
        }
        let mut accepted = vec![canonical.clone()];
        if mode == ConnectionMode::WebVpn {
            accepted.push(wrapped.replace("/https/", "/https-443/"));
        }
        for link in accepted {
            assert_eq!(recording(&link, mode).unwrap().sources[0].url, valid);
            assert_eq!(
                slides(&link, &link, mode).unwrap().slides[0].thumb_url,
                valid
            );
        }
    }
}

#[test]
fn 课堂媒体领域类型的调试输出不含地址() {
    let media = format!("https://{RESOURCE}/12.jpg?auth_key=fixture-media");
    let timeline = slides(&media, &media, ConnectionMode::Direct).unwrap();
    let session = recording(&media, ConnectionMode::Direct).unwrap();
    for debug in [
        format!("{session:?}"),
        format!("{:?}", session.sources[0]),
        format!("{timeline:#?}"),
        format!("{:?}", timeline.slides[0]),
    ] {
        assert!(!debug.contains(RESOURCE) && !debug.contains("fixture-media"));
    }
}

#[tokio::test]
async fn 课堂登录期间撤销代次后不保存或发送新令牌() {
    use crate::{
        ports::HttpTransport,
        session::{FileSessionStore, SessionSnapshot, SessionStore},
    };
    use std::sync::Arc;
    use tokio::sync::Notify;
    struct Pending(Arc<Notify>, Arc<Notify>);
    #[async_trait::async_trait]
    impl HttpTransport for Pending {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse> {
            assert!(request.url.contains("/casapi/index.php"));
            self.0.notify_one();
            self.1.notified().await;
            let mut response = HttpResponse::new(302, request.url, vec![]);
            response
                .headers
                .insert("Location".into(), vec![format!("https://{CLASS}/")]);
            response.headers.insert("Set-Cookie".into(),vec!["_token=%7Bi%3A0%3Bs%3A6%3A%22_token%22%3Bi%3A1%3Bs%3A8%3A%22TEST_JWT%22%3B%7D; Path=/; Secure".into()]);
            Ok(response)
        }
    }
    let root = crate::test_tmp::test_temp_dir("msa_revocation").unwrap();
    let store = FileSessionStore::new(&root).unwrap();
    store
        .compare_exchange(
            store.load_versioned().unwrap().revision,
            Some(&SessionSnapshot {
                mode: ConnectionMode::Direct,
                cookies: vec![],
                authenticated_at: 1,
                last_activity: 1,
            }),
        )
        .unwrap();
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let mut runtime = ClientRuntime::new(
        ConnectionMode::Direct,
        Pending(started.clone(), finish.clone()),
        store,
    )
    .unwrap();
    let mut sibling = runtime.fork_with_cookie_filter(|_| true);
    sibling.reset_msa();
    let (result, ()) = tokio::join!(auth::credential(&mut runtime, None), async {
        started.notified().await;
        sibling.renew_authentication_generation();
        finish.notify_one();
    });
    let error = result.unwrap_err();
    let revoked = auth::credential(&mut runtime, None).await.unwrap_err();
    assert_eq!(error.code, revoked.code);
    assert!(runtime.msa().credential().is_none());
}

#[test]
fn 课堂每日列表解析分页空结果并拒绝缺少课次标识的条目() {
    let body = json!({
        "code": 0,
        "total": "623",
        "list": [{
            "id": 1,
            "name": "第一时段",
            "list": [{
                "course_id": "160098",
                "sub_id": "6100038",
                "title": "夹具课程",
                "sub_title": "第15周星期2第1,2节",
                "course_code": "B000000001",
                "lecturer_name": "夹具教师",
                "room_name": "夹具教室",
                "start_at": "1797292800",
                "end_at": "1797298500",
                "sub_status": "6",
                "sub_resource_guid": "42db3521b82a40f2aa18c3e6262093b4"
            }]
        }]
    });
    let page = parse::day_courses(&body, "2026-12-15", 1, 20).unwrap();
    assert_eq!(page.date, "2026-12-15");
    assert_eq!(page.page, 1);
    assert_eq!(page.per_page, 20);
    assert_eq!(page.total, 623);
    assert_eq!(page.courses.len(), 1);
    let course = &page.courses[0];
    assert_eq!(course.course_id, "160098");
    assert_eq!(course.sub_id, "6100038");
    assert_eq!(course.lecturer, "夹具教师");
    assert_eq!(course.sub_status, "6");
    assert_eq!(
        course.resource_guid.as_deref(),
        Some("42db3521b82a40f2aa18c3e6262093b4")
    );

    let empty = json!({"code": 0, "total": "0", "list": []});
    let empty = parse::day_courses(&empty, "2026-12-15", 2, 20).unwrap();
    assert_eq!(empty.total, 0);
    assert!(empty.courses.is_empty());

    // 全局资源条目没有 MSA 课程与课次标识，不能当作课次。
    for bad in [
        json!({"code":0,"total":"1","list":[{"list":[{"course_id":"160098","title":"缺课次"}]}]}),
        json!({"code":0,"total":"1","list":[{"list":[{"course_id":"160098","sub_id":"abc"}]}]}),
        json!({"code":0,"total":"1","list":[{"id": 1}]}),
        json!({"code":0,"total":"1","list":[{"name":"非课次资源"}]}),
        json!({"code":0,"total":"1","list":[{"list":[{"course_id":"160098","sub_id":"6100038","title":"x","sub_title":"y","lecturer_name":"z","start_at":"1","end_at":"2","sub_status":"6","sub_resource_guid":"not-a-guid"}]}]}),
        json!({"code":0,"total":"bad","list":[]}),
    ] {
        assert!(parse::day_courses(&bad, "2026-12-15", 1, 20).is_err());
    }
}

#[test]
fn hzresource仅在可信媒体范围内允许() {
    let hz = format!("https://{HZ_RESOURCE}/12.jpg");
    assert_eq!(
        recording(&hz, ConnectionMode::Direct).unwrap().status,
        ClassroomStatus::Replay
    );
    assert_eq!(
        slides(&hz, &hz, ConnectionMode::Direct)
            .unwrap()
            .slides[0]
            .image_url,
        hz
    );
    for bad in [
        format!("http://{HZ_RESOURCE}/12.jpg"),
        format!("https://{HZ_RESOURCE}:8443/12.jpg"),
        format!("https://user@{HZ_RESOURCE}/12.jpg"),
        format!("https://{HZ_RESOURCE}.evil.example/12.jpg"),
        format!("https://evil.example/12.jpg"),
    ] {
        assert!(recording(&bad, ConnectionMode::Direct).is_err(), "{bad}");
        assert!(slides(&bad, &hz, ConnectionMode::Direct).is_err(), "{bad}");
        assert!(slides(&hz, &bad, ConnectionMode::Direct).is_err(), "{bad}");
    }
}
