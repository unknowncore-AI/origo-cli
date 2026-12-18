"""Compare each runnable scope once, instead of every task at every admission."""
from collections import defaultdict
from heapq import heapify, heappop


class WorkQueue:
    def __init__(self, ready, scopes, *, lane, demanded, requested, work_at):
        self.scopes, self.lane, self.demanded = scopes, lane, demanded
        self.queues = defaultdict(list)
        for key in ready:
            self.queues[self._group(key)].append((work_at[key], key not in requested, key))
        for queue in self.queues.values():
            heapify(queue)

    def _group(self, key):
        lane = "discover" if key[0] == "discover" else self.lane(key)
        return lane, self.scopes[key], key in self.demanded

    def heads(self, available):
        return [queue[0][2] for (lane, _, _), queue in self.queues.items()
                if lane == "discover" or available[lane] > 0]

    def remove(self, key):
        group = self._group(key)
        queue = self.queues[group]
        selected = heappop(queue)[2]
        assert selected == key
        if not queue:
            del self.queues[group]
