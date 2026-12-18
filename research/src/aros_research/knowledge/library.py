"""Knowledge organization over the existing Universe object catalog."""


class KnowledgeLibrary:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.universe = knowledge.universe

    def _present(self, record):
        return self.knowledge.annotate_files({"items": [record]})["items"][0]

    def read(self, ref, *, scope):
        return self._present(self.universe.library_read(ref, scope=scope))

    def update(self, ref, *, scope, command_id, expected_revision=None,
               state=None, favorite=None, labels=None, add_labels=None, remove_labels=None):
        changes = {name: value for name, value in {
            "expected_revision": expected_revision, "state": state,
            "favorite": favorite, "labels": labels, "add_labels": add_labels,
            "remove_labels": remove_labels}.items() if value is not None}
        record = self.universe.library_update(ref, scope=scope, command_id=command_id, **changes)
        if state is not None:
            from .document_link_index import wake_visibility
            wake_visibility(self.knowledge.db, record)
        return self._present(record)

    def list(self, *, scope, query="", kind=None, category=None, cursor=None,
             limit=20, filter=None):
        if category is None and kind is None:
            category = "all"
        return self.knowledge.find(query, scope=scope, kind=kind, category=category,
            cursor=cursor, limit=limit, library_filter=filter)
