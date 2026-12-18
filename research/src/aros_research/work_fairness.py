"""Share admission between users, then their workspaces and projects."""
from collections import Counter, defaultdict


def groups(scope):
    if scope[0] == "material":
        return tuple(scope[:length] for length in (2, 3, 4))
    return (scope,)


class WorkFairness:
    def __init__(self):
        self.sequence = 0
        self.served = {}
        self.rounds = {}
        self.occupied = Counter()

    def retain(self, scopes):
        retained = {group for scope in set(scopes) for group in groups(scope)}
        self.served = {group: self.served.get(group, self.sequence) for group in retained}
        parents = {group[:-1] for group in retained}
        self.rounds = {parent: self.rounds.get(parent, 0) for parent in parents}

    def prepare(self, scopes, occupied):
        children = defaultdict(set)
        for scope in scopes:
            for group in groups(scope):
                self.served.setdefault(group, self.sequence)
                children[group[:-1]].add(group)
        for parent, waiting in children.items():
            previous = self.rounds.setdefault(parent, 0)
            if all(self.served[group] > previous for group in waiting):
                self.rounds[parent] = self.sequence
        self.occupied = Counter()
        for scope, count in occupied.items():
            for group in groups(scope):
                self.occupied[group] += count

    def order(self, scope):
        order = tuple((self.served[group] > self.rounds[group[:-1]],
                       self.occupied[group], self.served[group]) for group in groups(scope))
        return order + (order[-1],) * (3 - len(order))

    def admitted(self, scope):
        self.sequence += 1
        for group in groups(scope):
            self.served[group] = self.sequence
