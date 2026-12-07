import React, { useState } from "react";
import { createRoot } from "react-dom/client";

const STORAGE_KEY = "task-list-fixture-v1";

function loadTasks() {
  try {
    const saved = JSON.parse(window.localStorage.getItem(STORAGE_KEY) ?? "[]");
    if (!Array.isArray(saved)) return [];
    return saved.filter((task) =>
      task && typeof task.id === "string" && typeof task.text === "string" && typeof task.completed === "boolean",
    );
  } catch {
    return [];
  }
}

function makeId() {
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

function TaskRow({ task, onComplete, onEdit, onDelete }) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(task.text);

  function saveEdit() {
    const nextText = draft.trim();
    if (nextText) onEdit(task.id, nextText);
    setEditing(false);
  }

  function handleEditKey(event) {
    if (event.key === "Enter") {
      event.preventDefault();
      saveEdit();
    } else if (event.key === "Escape") {
      setDraft(task.text);
      setEditing(false);
    }
  }

  return (
    <li className={`task-row${task.completed ? " task-row--completed" : ""}`}>
      <input
        className="task-checkbox"
        type="checkbox"
        checked={task.completed}
        aria-label={`Complete: ${task.text}`}
        onChange={(event) => onComplete(task.id, event.target.checked)}
      />
      {editing ? (
        <input
          className="edit-input"
          aria-label={`Edit task: ${task.text}`}
          value={draft}
          autoFocus
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={handleEditKey}
          onBlur={saveEdit}
        />
      ) : (
        <span className="task-title" data-task-title>{task.text}</span>
      )}
      <div className="task-actions">
        {!editing && (
          <button className="quiet-button" type="button" aria-label={`Edit task: ${task.text}`} onClick={() => setEditing(true)}>
            Edit
          </button>
        )}
        <button className="quiet-button" type="button" aria-label={`Delete task: ${task.text}`} onClick={() => onDelete(task.id)}>
          Delete
        </button>
      </div>
    </li>
  );
}

function TaskList() {
  const [tasks, setTasks] = useState(loadTasks);
  const [newTask, setNewTask] = useState("");
  const [filter, setFilter] = useState("all");

  function updateTasks(nextTasks) {
    setTasks(nextTasks);
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(nextTasks));
  }

  function addTask(event) {
    event.preventDefault();
    const text = newTask.trim();
    if (!text) return;
    updateTasks([...tasks, { id: makeId(), text, completed: false }]);
    setNewTask("");
  }

  const visibleTasks = tasks.filter((task) => {
    if (filter === "active") return !task.completed;
    if (filter === "completed") return task.completed;
    return true;
  });
  const activeCount = tasks.filter((task) => !task.completed).length;
  const completedCount = tasks.length - activeCount;

  return (
    <div className="task-card">
      <form className="task-form" onSubmit={addTask}>
        <input
          aria-label="New task"
          autoComplete="off"
          placeholder="What needs doing?"
          value={newTask}
          onChange={(event) => setNewTask(event.target.value)}
        />
        <button className="add-button" type="submit">Add task</button>
      </form>
      {visibleTasks.length > 0 ? (
        <ul className="task-list" aria-label="Tasks">
          {visibleTasks.map((task) => (
            <TaskRow
              key={task.id}
              task={task}
              onComplete={(id, completed) => updateTasks(tasks.map((item) => item.id === id ? { ...item, completed } : item))}
              onEdit={(id, text) => updateTasks(tasks.map((item) => item.id === id ? { ...item, text } : item))}
              onDelete={(id) => updateTasks(tasks.filter((item) => item.id !== id))}
            />
          ))}
        </ul>
      ) : (
        <p className="empty-state" role="status">
          {tasks.length === 0 ? "Nothing on the list yet." : `No ${filter} tasks right now.`}
        </p>
      )}
      <div className="task-toolbar">
        <span>{activeCount} {activeCount === 1 ? "task" : "tasks"} left</span>
        <div className="task-filters" role="group" aria-label="Filter tasks">
          {[
            ["all", "All"],
            ["active", "Active"],
            ["completed", "Completed"],
          ].map(([value, label]) => (
            <button
              key={value}
              className="filter-button"
              type="button"
              aria-pressed={filter === value}
              onClick={() => setFilter(value)}
            >
              {label}
            </button>
          ))}
        </div>
        {completedCount > 0 && (
          <button className="quiet-button clear-button" type="button" onClick={() => updateTasks(tasks.filter((task) => !task.completed))}>
            Clear completed
          </button>
        )}
      </div>
    </div>
  );
}

createRoot(document.getElementById("app")).render(<TaskList />);
