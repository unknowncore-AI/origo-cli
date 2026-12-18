"""Research collections are Native library views over existing objects."""


class KnowledgeLibraryCollections:
    def __init__(self, knowledge):
        self.universe = knowledge.universe

    def read(self, ref, *, scope):
        return self.universe.library_collection_read(ref, scope=scope)

    def list(self, *, scope, parent_ref=None, member_ref=None, cursor=None,
             limit=50, library_filter=None):
        return self.universe.library_collection_list(scope=scope, parent_ref=parent_ref,
            member_ref=member_ref, cursor=cursor, limit=limit, library_filter=library_filter)

    def save(self, *, scope, command_id, title, description, parent_ref, base_ref=None):
        return self.universe.library_collection_save(scope=scope, command_id=command_id,
            title=title, description=description, parent_ref=parent_ref, base_ref=base_ref)

    def member(self, *, scope, command_id, collection_ref, member_ref, present,
               expected_revision=None):
        return self.universe.library_member_update(scope=scope, command_id=command_id,
            collection_ref=collection_ref, member_ref=member_ref, present=present,
            expected_revision=expected_revision)
