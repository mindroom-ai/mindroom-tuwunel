use tuwunel_core::Result;

use crate::admin_command;

#[admin_command]
pub(super) async fn rebuild_thread_link_index(&self) -> Result {
	self.services
		.timeline
		.rebuild_thread_link_index()
		.await?;
	self.write_str("Rebuilt the thread-link index.")
		.await
}
