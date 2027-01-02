use super::{LocalId, Part, Reduction, egress::search, identity};
use ck_provider::codec::{
    Result,
    document::{Document, Value},
    event::Kind,
};

impl Reduction {
    /// A search splits a message. Later blocks still refer to the same local item.
    pub(super) fn search(&mut self, item: usize, call: LocalId) -> Result<()> {
        let local = self.items[item].local;
        let index = self.push_item(None, "assistant", false, false)?;
        let doc = &mut self.staging;
        let search = doc.add(None, Value::Object)?;
        doc.set_id(search, "id", identity::answer_id("ws_", self.answer, call)?)?;
        // Without a result, the search failed.
        doc.set(search, "status", Value::Text("failed"))?;
        search::initialize(doc, search)?;
        self.searches.push((call, search))?;
        self.complete_block(index, Part::Search, search)?;
        self.push_item(local, "assistant", false, true)?;
        Ok(())
    }

    pub(super) fn search_event(&mut self, kind: Kind, event: &mut Document, x: usize, search: usize) -> Result<()> {
        if kind == Kind::ToolEnd
            && let Some(query) = event.member(x, "web_search_query")?
        {
            let doc = &mut self.staging;
            let adopted = doc.adopt_record(event)?;
            let query = doc.copy_adopted(event, query, adopted, None)?;
            doc.rename(query, "query")?;
            doc.append(doc.required(search, "action")?, query)?;
        }
        if kind == Kind::ToolResult && !search::result_failed(event, event.required(event.root(), "value")?)? {
            self.staging.set(search, "status", Value::Text("completed"))?;
        }
        Ok(())
    }
}
