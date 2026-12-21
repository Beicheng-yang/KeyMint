use roxmltree::Node;

pub(crate) const ARG: &str = "--scheduled-start";
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StartupTask {
    Absent,
    Disabled,
    Current,
    OtherCopy,
    Unverified,
}

impl StartupTask {
    pub(crate) fn for_display(detected: Option<Self>, elevated: bool, admin_intent: bool) -> Self {
        match detected {
            Some(Self::Absent) if !elevated && admin_intent => Self::Unverified,
            Some(task) => task,
            None => Self::Unverified,
        }
    }

    pub(crate) fn enabled(self) -> bool {
        matches!(self, Self::Current | Self::OtherCopy)
    }

    pub(crate) fn needs_cleanup(self) -> bool {
        self != Self::Absent
    }

    pub(crate) fn label(self, normal: bool) -> &'static str {
        match self {
            Self::Current => "管理员权限自启",
            Self::OtherCopy => "管理员自启使用另一受保护副本",
            Self::Unverified => "待核实（需管理员权限）",
            _ if normal => "普通权限自启",
            Self::Disabled => "已关闭（管理员任务已禁用）",
            Self::Absent => "已关闭",
        }
    }
}

const SOURCE: &str = "KeyMint.Autostart.v1";
const NS: &str = "http://schemas.microsoft.com/windows/2004/02/mit/task";

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn task_xml(sid: &str, name: &str, path: &str) -> String {
    let path = escape(path);
    let name = escape(name);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="{NS}">
<RegistrationInfo><Source>{SOURCE}</Source><URI>\{name}</URI></RegistrationInfo>
<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
<Principals><Principal id="KeyMint"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>
<Actions Context="KeyMint"><Exec><Command>{path}</Command><Arguments>{ARG}</Arguments></Exec></Actions>
</Task>"#
    )
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    let mut matches = node
        .children()
        .filter(|child| child.has_tag_name((NS, name)));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn sole_child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    let mut children = node.children().filter(Node::is_element);
    let first = children.next()?;
    (first.has_tag_name((NS, name)) && children.next().is_none()).then_some(first)
}

fn text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)?.text()
}

pub(crate) fn command_path(
    xml: &str,
    sid: &str,
    name: &str,
    resolve_account: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let parsed =
        roxmltree::Document::parse(xml).map_err(|e| format!("无法读取自启任务 XML：{e}"))?;
    let root = parsed.root_element();
    let matches_user = |id: &str| {
        id.eq_ignore_ascii_case(sid)
            || (id.contains('\\')
                && resolve_account(id).is_some_and(|id| id.eq_ignore_ascii_case(sid)))
    };
    let verify = || {
        if !root.has_tag_name((NS, "Task")) {
            return None;
        }
        let registration = child(root, "RegistrationInfo")?;
        let trigger = sole_child(child(root, "Triggers")?, "LogonTrigger")?;
        let principal = sole_child(child(root, "Principals")?, "Principal")?;
        let action = sole_child(child(root, "Actions")?, "Exec")?;
        let settings = child(root, "Settings")?;
        if text(registration, "Source")? != SOURCE
            || !text(registration, "URI")?.eq_ignore_ascii_case(&format!(r"\{name}"))
            || !matches_user(text(trigger, "UserId")?)
            || text(trigger, "Enabled").is_some_and(|enabled| enabled.eq_ignore_ascii_case("false"))
            || !matches_user(text(principal, "UserId")?)
            || text(principal, "LogonType")? != "InteractiveToken"
            || text(principal, "RunLevel")? != "HighestAvailable"
            || text(action, "Arguments")? != ARG
            || action.children().filter(Node::is_element).count() != 2
            || text(settings, "MultipleInstancesPolicy")? != "IgnoreNew"
            || text(settings, "DisallowStartIfOnBatteries")? != "false"
            || text(settings, "StopIfGoingOnBatteries")? != "false"
            || text(settings, "ExecutionTimeLimit")? != "PT0S"
        {
            return None;
        }
        Some(text(action, "Command")?.to_owned())
    };
    verify().ok_or_else(|| "检测到同名任务，任务归属或执行内容无法确认。".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_state_distinguishes_absent_disabled_and_unverified() {
        use StartupTask::*;
        assert!(!Absent.needs_cleanup());
        for task in [Disabled, Current, OtherCopy, Unverified] {
            assert!(task.needs_cleanup());
        }
        assert!(!Unverified.enabled());
        assert!(!Disabled.enabled());
        assert!(Current.enabled());
        assert!(OtherCopy.enabled());
        assert_eq!(Unverified.label(true), "待核实（需管理员权限）");
        assert_eq!(Disabled.label(true), "普通权限自启");
    }

    #[test]
    fn ordinary_startup_status_reports_visible_tasks_and_uncertain_absence() {
        use StartupTask::*;
        assert_eq!(StartupTask::for_display(Some(Current), false, true), Current);
        assert_eq!(StartupTask::for_display(Some(Absent), false, true), Unverified);
        assert_eq!(StartupTask::for_display(Some(Absent), true, true), Absent);
        assert_eq!(StartupTask::for_display(Some(Absent), false, false), Absent);
        assert_eq!(StartupTask::for_display(None, false, false), Unverified);
    }

    const SID: &str = "S-1-5-21-120-340-560-1001";
    const NAME: &str = "KeyMint_S_1_5_21_120_340_560_1001";
    const PATH: &str = r"C:\Program Files\KeyMint\KeyMint.exe";
    const EXPORT: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Source>KeyMint.Autostart.v1</Source>
    <Date>2026-12-18T09:15:00</Date>
    <Author>WORKSTATION\yangyang</Author>
    <URI>\KeyMint_S_1_5_21_120_340_560_1001</URI>
  </RegistrationInfo>
  <Triggers><LogonTrigger><UserId>WORKSTATION\yangyang</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="KeyMint"><UserId>s-1-5-21-120-340-560-1001</UserId>
    <LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="KeyMint"><Exec><Command>C:\Program Files\KeyMint\KeyMint.exe</Command>
    <Arguments>--scheduled-start</Arguments></Exec>
  </Actions>
</Task>"#;

    fn account(user: &str) -> Option<String> {
        (user == r"WORKSTATION\yangyang").then(|| SID.to_ascii_lowercase())
    }

    #[test]
    fn accepts_scheduler_export_with_an_account_name_and_default_trigger_state() {
        assert_eq!(
            command_path(EXPORT, SID, &NAME.to_ascii_lowercase(), account).unwrap(),
            PATH
        );
        assert!(command_path(EXPORT, SID, NAME, |_| None).is_err());
    }

    #[test]
    fn rejects_wrong_owner_marker_uri_and_actions() {
        for xml in [
            EXPORT.replace(SOURCE, "Other.App"),
            EXPORT.replace(NAME, "KeyMint_S_1_5_21_999"),
            EXPORT.replace(
                "</Actions>",
                "<Exec><Command>other.exe</Command></Exec></Actions>",
            ),
            EXPORT.replace(ARG, "--unexpected"),
            EXPORT.replace("<LogonTrigger>", "<LogonTrigger><Enabled>false</Enabled>"),
        ] {
            assert!(command_path(&xml, SID, NAME, account).is_err(), "{xml}");
        }
    }

    #[test]
    fn writes_matching_task_identity_and_round_trips_escaped_path() {
        let path = r"C:\Program Files\A & B\KeyMint.exe";
        let xml = task_xml(SID, NAME, path);
        assert!(xml.contains(&format!(r"<URI>\{NAME}</URI>")));
        assert_eq!(command_path(&xml, SID, NAME, |_| None).unwrap(), path);
    }
}
